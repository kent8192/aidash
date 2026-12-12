from pathlib import Path

from helper_transport import MODULES


def test_control_image_copies_all_helper_modules():
    dockerfile = Path(__file__).with_name('control.Dockerfile').read_text()
    stages = {}
    for line in dockerfile.replace('\\\n', ' ').splitlines():
        fields = line.split()
        if not fields:
            continue
        if fields[0] == 'FROM':
            stage = fields[-1]
            stages[stage] = stages.get(fields[1], set()).copy()
        elif fields[0] == 'COPY' and fields[-1] == '/opt/aidash/':
            stages[stage].update(fields[1:-1])

    assert {module + '.py' for module in MODULES} <= stages['control']
