"""Task Pod reservation policy: start small, follow use, keep the capacity a ceiling.

The Pod's pod-level requests are its reservation; its pod-level limits are the
Task Pod capacity and never change.  The host cgroup is the only source of use:
the Sentry's pod-level ancestor reports ``memory.current`` and
``cpu.stat usage_usec`` (see ``node_guard.read_pod_usage``).

Samples are 10-second observations.  Memory grows when the latest use is above
80 % of the request and shrinks when the 10-minute peak is below 50 %.  CPU does
the same on its 1-minute average and its 10-minute peak.  A shrink waits 10
minutes after the previous shrink so a burst cannot ratchet the Pod down twice
in a row.
"""

DEFAULT_START_CPU_MILLIS = 250
DEFAULT_FLOOR_CPU_MILLIS = 100
DEFAULT_START_MEMORY_BYTES = 512 << 20
DEFAULT_FLOOR_MEMORY_BYTES = 256 << 20

CPU_STEP_MILLIS = 50
MEMORY_STEP_BYTES = 128 << 20
SAMPLE_WINDOW_SECONDS = 600
SAMPLE_INTERVAL_SECONDS = 10
# Samples are jittered and the oldest row is pruned at ``now - window``, so a
# full window shows as a span a little under SAMPLE_WINDOW_SECONDS.
SPAN_TOLERANCE_SECONDS = 2 * SAMPLE_INTERVAL_SECONDS
CPU_AVERAGE_SECONDS = 60
GROW_PERCENT = 80
SHRINK_PERCENT = 50
SHRINK_COOLDOWN_SECONDS = 600

RESERVATION_FIELDS = (
    'start_cpu_millis',
    'floor_cpu_millis',
    'start_memory_bytes',
    'floor_memory_bytes',
)


def cpu_quantity(millis):
    """Format millicores the way the Pod spec expects (``250m`` or ``1``)."""
    if type(millis) is not int or millis <= 0:
        raise ValueError('cpu millicores must be a positive integer')
    return str(millis // 1000) if millis % 1000 == 0 else f'{millis}m'


def cpu_millis(value):
    """Parse a Kubernetes CPU quantity into millicores without float drift."""
    from decimal import Decimal, InvalidOperation
    import re

    text = str(value).strip()
    match = re.fullmatch(r'([0-9]+(?:\.[0-9]+)?)(m)?', text)
    if not match:
        raise ValueError('invalid Kubernetes CPU quantity')
    try:
        number = Decimal(match.group(1))
    except InvalidOperation:
        raise ValueError('invalid Kubernetes CPU quantity') from None
    millis = number if match.group(2) else number * 1000
    if millis != int(millis) or int(millis) <= 0:
        raise ValueError('invalid Kubernetes CPU quantity')
    return int(millis)


def _positive(value, name):
    if type(value) is not int or value <= 0:
        raise ValueError(f'{name} must be a positive integer')
    return value


def resolve(settings, capacity_cpu_millis, capacity_memory_bytes):
    """Resolve the start/floor reservation, built-in defaults when the server omits it.

    An explicit server object must satisfy floor <= start <= the resolved Task Pod
    capacity.  The built-in defaults are clamped into a smaller capacity instead:
    a server that predates the field still runs on a small Deployment ceiling.
    """
    capacity_cpu = _positive(capacity_cpu_millis, 'Task Pod capacity CPU')
    capacity_memory = _positive(capacity_memory_bytes, 'Task Pod capacity memory')
    raw = settings.get('task_reservation')
    if raw is None:
        start_cpu = min(DEFAULT_START_CPU_MILLIS, capacity_cpu)
        floor_cpu = min(DEFAULT_FLOOR_CPU_MILLIS, start_cpu)
        start_memory = min(DEFAULT_START_MEMORY_BYTES, capacity_memory)
        floor_memory = min(DEFAULT_FLOOR_MEMORY_BYTES, start_memory)
    else:
        if not isinstance(raw, dict) or set(raw) != set(RESERVATION_FIELDS):
            raise ValueError('invalid Task Pod reservation')
        start_cpu = _positive(raw['start_cpu_millis'], 'start_cpu_millis')
        floor_cpu = _positive(raw['floor_cpu_millis'], 'floor_cpu_millis')
        start_memory = _positive(raw['start_memory_bytes'], 'start_memory_bytes')
        floor_memory = _positive(raw['floor_memory_bytes'], 'floor_memory_bytes')
        if floor_cpu > start_cpu or start_cpu > capacity_cpu:
            raise ValueError('Task Pod CPU reservation must satisfy floor <= start <= capacity')
        if floor_memory > start_memory or start_memory > capacity_memory:
            raise ValueError('Task Pod memory reservation must satisfy floor <= start <= capacity')
    return {
        'start_cpu_millis': start_cpu,
        'floor_cpu_millis': floor_cpu,
        'start_memory_bytes': start_memory,
        'floor_memory_bytes': floor_memory,
    }


def _ceil_step(value, step):
    return ((value + step - 1) // step) * step


def _ceil_millis(value):
    from math import ceil

    # The guard reports whole microseconds; rounding the derived float keeps a
    # 1499.9999999 from becoming 1550m after the 50m step.
    return int(ceil(round(value, 6)))


class ReservationSamples:
    """A per-Pod ring of ``(sampled_at, memory_current, cpu_usage_usec)`` rows."""

    def __init__(self, window_seconds=SAMPLE_WINDOW_SECONDS):
        self.window_seconds = window_seconds
        self.rows = []
        self.cpu_rates = []

    def add(self, sampled_at, memory_bytes, cpu_usage_usec):
        if type(sampled_at) not in (int, float) or not isinstance(memory_bytes, int) or not isinstance(
                cpu_usage_usec, int):
            raise ValueError('invalid reservation sample')
        if memory_bytes < 0 or cpu_usage_usec < 0:
            raise ValueError('invalid reservation sample')
        if self.rows and sampled_at <= self.rows[-1][0]:
            return
        if self.rows and cpu_usage_usec < self.rows[-1][2]:
            self.rows.clear()
            self.cpu_rates.clear()
        self.rows.append((sampled_at, memory_bytes, cpu_usage_usec))
        self._prune(sampled_at)
        # Keep the rate at its end time so the oldest minute stays complete
        # after its starting sample has left the memory window.
        cutoff = sampled_at - CPU_AVERAGE_SECONDS
        for left, right in zip(self.rows, self.rows[1:]):
            if left[0] <= cutoff < right[0]:
                gap = right[0] - left[0]
                if cutoff != left[0] and gap > 2 * SAMPLE_INTERVAL_SECONDS:
                    break
                # Interpolate the cumulative counter at the minute boundary.
                fraction = (cutoff - left[0]) / gap
                start = left[2] + (right[2] - left[2]) * fraction
                rate = (cpu_usage_usec - start) / (CPU_AVERAGE_SECONDS * 1000)
                self.cpu_rates.append((sampled_at, rate))
                break

    def _prune(self, now):
        cutoff = now - self.window_seconds
        self.rows = [row for row in self.rows if row[0] >= cutoff]
        self.cpu_rates = [row for row in self.cpu_rates if row[0] >= cutoff]

    def span(self, now):
        self._prune(now)
        if len(self.rows) < 2:
            return 0
        return self.rows[-1][0] - self.rows[0][0]

    def latest_memory(self):
        return self.rows[-1][1] if self.rows else None

    def memory_peak(self, now):
        self._prune(now)
        return max((row[1] for row in self.rows), default=None)

    def covers_window(self, now):
        if self.span(now) < SAMPLE_WINDOW_SECONDS - SPAN_TOLERANCE_SECONDS:
            return False
        max_gap = 2 * SAMPLE_INTERVAL_SECONDS
        return (now - self.rows[-1][0] <= max_gap
                and all(b[0] - a[0] <= max_gap for a, b in zip(self.rows, self.rows[1:])))

    def cpu_millicores(self, now):
        """The CPU rate over the last minute, ending at the latest sample."""
        self._prune(now)
        if self.cpu_rates and self.cpu_rates[-1][0] == self.rows[-1][0]:
            return self.cpu_rates[-1][1]
        return None

    def cpu_peak_millicores(self, now):
        """The largest 1-minute average observed in the sample window."""
        self._prune(now)
        return max((rate for _, rate in self.cpu_rates), default=None)


def decide(*, current_cpu_millis, current_memory_bytes, capacity_cpu_millis, capacity_memory_bytes,
           floor_cpu_millis, floor_memory_bytes, samples, now, last_shrink_at=None):
    """Return the next reservation, or ``None`` when the Pod already fits.

    The returned mapping is ``{'cpu_millis', 'memory_bytes', 'grew', 'shrank'}``.
    Memory and CPU changes are decided together; the caller sends one resize patch.
    """
    current_cpu = _positive(current_cpu_millis, 'current CPU')
    current_memory = _positive(current_memory_bytes, 'current memory')
    capacity_cpu = _positive(capacity_cpu_millis, 'capacity CPU')
    capacity_memory = _positive(capacity_memory_bytes, 'capacity memory')
    floor_cpu = _positive(floor_cpu_millis, 'floor CPU')
    floor_memory = _positive(floor_memory_bytes, 'floor memory')
    if not current_cpu <= capacity_cpu or not current_memory <= capacity_memory:
        raise ValueError('a reservation cannot exceed the Task Pod capacity')
    if floor_cpu > current_cpu or floor_memory > current_memory:
        raise ValueError('a reservation cannot fall below its floor')
    if type(now) not in (int, float):
        raise ValueError('invalid sample time')
    if last_shrink_at is not None and type(last_shrink_at) not in (int, float):
        raise ValueError('invalid shrink time')

    target_cpu, target_memory = current_cpu, current_memory
    memory_grew = cpu_grew = False

    used = samples.latest_memory()
    if used is not None and used * 100 > current_memory * GROW_PERCENT:
        wanted = _ceil_step(used * 3 // 2, MEMORY_STEP_BYTES)
        wanted = min(capacity_memory, max(current_memory, wanted))
        if wanted > current_memory:
            target_memory, memory_grew = wanted, True

    rate = samples.cpu_millicores(now)
    if rate is not None and rate * 100 > current_cpu * GROW_PERCENT:
        wanted = _ceil_step(_ceil_millis(rate * 1.5), CPU_STEP_MILLIS)
        wanted = min(capacity_cpu, max(current_cpu, wanted))
        if wanted > current_cpu:
            target_cpu, cpu_grew = wanted, True

    # A shrink needs a full window and the cooldown.  Each resource is decided
    # independently, so a memory-heavy Task can grow memory while its CPU share
    # shrinks; one patch carries both.
    cool = last_shrink_at is None or now - last_shrink_at >= SHRINK_COOLDOWN_SECONDS
    can_shrink = cool and samples.covers_window(now)
    if not memory_grew and can_shrink:
        peak = samples.memory_peak(now)
        if peak is not None and peak * 100 < current_memory * SHRINK_PERCENT:
            wanted = max(floor_memory, _ceil_step(peak * 5 // 4, MEMORY_STEP_BYTES))
            wanted = min(wanted, current_memory)
            if wanted < current_memory:
                target_memory = wanted
    if not cpu_grew and can_shrink and rate is not None:
        cpu_peak = samples.cpu_peak_millicores(now)
        if cpu_peak is not None and cpu_peak * 100 < current_cpu * SHRINK_PERCENT:
            wanted = max(floor_cpu, _ceil_step(_ceil_millis(cpu_peak * 1.25), CPU_STEP_MILLIS))
            wanted = min(wanted, current_cpu)
            if wanted < current_cpu:
                target_cpu = wanted

    if target_cpu == current_cpu and target_memory == current_memory:
        return None
    return {
        'cpu_millis': target_cpu,
        'memory_bytes': target_memory,
        'grew': memory_grew or cpu_grew,
        'shrank': target_cpu < current_cpu or target_memory < current_memory,
    }
