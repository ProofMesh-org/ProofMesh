"""Exercise the Rust crash fixture in two offline, rootless Podman containers."""
import argparse
import json
from pathlib import Path
import shutil
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--image', default='docker.io/library/debian:trixie',
                        help='already installed image compatible with the test executable')
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[1]
    build = subprocess.run(['cargo', 'test', '--locked', '--offline', '--manifest-path',
                            str(root / 'rust/Cargo.toml'), '-p', 'pm-host', '--lib', '--no-run',
                            '--message-format=json'], check=True, capture_output=True, text=True)
    executable = next(row['executable'] for line in build.stdout.splitlines()
                      if (row := json.loads(line)).get('executable') and row['target']['kind'] == ['lib'])
    with tempfile.TemporaryDirectory(prefix='pm-archive-smoke-') as tmp:
        work = Path(tmp)
        volume = work / 'volume'
        volume.mkdir(mode=0o700)
        shutil.copy2(executable, work / 'fixture')
        cidfile = work / 'writer.cid'
        options = ['podman', 'run', '--pull=never', '--network=none', '--read-only',
                   '-v', f'{work}/fixture:/fixture:ro,Z', '-v', f'{volume}:/archive:Z',
                   '-e', 'PM_TEST_ARCHIVE_CRASH_CHILD=/archive', '--entrypoint=/fixture']
        test = [args.image, '--exact', 'archive::tests::archive_crash_child', '--nocapture']
        created = False
        try:
            # Observe the child's durable-write barrier through stdout while it waits on stdin.
            with subprocess.Popen([*options, '--cidfile', str(cidfile), '-i', *test], stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, text=True) as process:
                for line in process.stdout:
                    if 'ARCHIVE_CHILD_READY' in line:
                        created = True
                        break
                if not created:
                    raise RuntimeError('fixture failed before its persistence barrier')
                subprocess.run(['podman', 'kill', '--signal', 'KILL', cidfile.read_text().strip()], check=True)
                if process.wait(timeout=30) != 137:
                    raise RuntimeError('first container did not exit on SIGKILL')
            subprocess.run([*options, '--rm', '-e', 'PM_TEST_ARCHIVE_REOPEN=1', *test], check=True)
            print('New offline container recovered IDs 1 and 2, appended ID 3 and verified all three.')
        finally:
            if cidfile.exists():
                subprocess.run(['podman', 'rm', '--force', '--ignore', cidfile.read_text().strip()], check=True)


if __name__ == '__main__':
    main()
