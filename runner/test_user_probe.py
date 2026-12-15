import errno
import resource
from unittest.mock import patch

from user_probe import fork_denied_within, process_limit_locked


def test_process_limit_locked_requires_the_unchanged_limit_to_be_rejected():
    with patch('user_probe.resource.setrlimit', side_effect=PermissionError(errno.EPERM, 'locked')):
        assert process_limit_locked(128, 128) is True
    with patch('user_probe.resource.setrlimit') as set_limit:
        assert process_limit_locked(128, 128) is False
        set_limit.assert_called_once_with(resource.RLIMIT_NPROC, (128, 128))
    with patch('user_probe.resource.setrlimit', side_effect=OSError(errno.EINVAL, 'invalid')):
        assert process_limit_locked(128, 128) is False
    assert process_limit_locked(129, 128) is False
    assert process_limit_locked(-1, -1) is False


def test_fork_probe_stops_at_the_guest_ceiling():
    with patch('user_probe.os.fork', side_effect=OSError(errno.EAGAIN, 'limit')):
        assert fork_denied_within(4) is True
    with patch('user_probe.os.fork', side_effect=range(100, 105)), patch('user_probe.os.waitpid') as wait:
        assert fork_denied_within(4) is False
        assert wait.call_count == 5
    assert fork_denied_within(0) is False
