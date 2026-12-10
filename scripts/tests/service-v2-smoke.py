#!/usr/bin/env python3
"""Exercise the desktop's real Rust IPC client without touching the host daemon.

Usage: python3 scripts/tests/service-v2-smoke.py <compiled integration-test binary> [extracted-deb]
Requires sudo and Linux mount, PID and network namespaces.
"""
import json
import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import shutil
import shlex
from unittest.mock import patch


def inside(test_binary, host_mount, host_network, package_root):
    assert os.readlink('/proc/self/ns/mnt') != host_mount
    assert os.readlink('/proc/self/ns/net') != host_network
    subprocess.run(['mount', '--make-rprivate', '/'], check=True)
    for target in ['/run', '/var/lib/nyanpasu-service', '/etc/nyanpasu-service']:
        subprocess.run(['mount', '-t', 'tmpfs', '-o', 'mode=0755', 'tmpfs', target], check=True)
    subprocess.run(['ip', 'link', 'set', 'lo', 'up'], check=True)
    project = Path(__file__).resolve().parents[2]
    sidecars = project / 'backend/tauri/sidecar'
    def binary(name):
        return (Path(package_root) / 'usr/bin' / name if package_root != '-'
                else sidecars / f'{name}-x86_64-unknown-linux-gnu')
    with tempfile.TemporaryDirectory(prefix='nyanpasu-service-compat-') as temp:
        root = Path(temp)
        for directory in ['config', 'data', 'bin']:
            (root / directory).mkdir()
        root.chmod(0o755)
        desktop_uid = int(os.environ['SUDO_UID'])
        desktop_gid = int(os.environ['SUDO_GID'])
        for directory in ['config', 'data']:
            os.chown(root / directory, desktop_uid, desktop_gid)
        for name in ['mihomo', 'mihomo-alpha', 'clash']:
            shutil.copy2(binary(name), root / 'bin' / name)
        config = root / 'config' / 'smoke.json'
        config.write_text(json.dumps({
            'mixed-port': 17891,
            'external-controller': '127.0.0.1:17892',
            'mode': 'rule', 'log-level': 'warning',
            'unified-delay': False, 'dns': {'enable': False},
            'rules': ['MATCH,DIRECT'],
        }))
        os.chown(config, desktop_uid, desktop_gid)
        migration_path = (Path(package_root) / 'usr/lib/nyanpasu/migrate-service-v2.py'
                          if package_root != '-' else project / 'backend/tauri/debian/migrate-service-v2.py')
        sys.dont_write_bytecode = True
        spec = importlib.util.spec_from_file_location('service_migration', migration_path)
        migration = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(migration)
        with (root / 'server.log').open('w+') as log:
            arguments = [
                'server', '--nyanpasu-config-dir', str(root / 'config'),
                '--nyanpasu-data-dir', str(root / 'data'),
                '--nyanpasu-app-dir', str(root / 'bin'), '--service',
            ]
            def launch(executable):
                return subprocess.Popen([str(executable), *arguments], cwd=root,
                                        stdout=log, stderr=subprocess.STDOUT)
            def wait_ready():
                for _ in range(100):
                    if server.poll() is not None:
                        raise RuntimeError('isolated service exited during startup')
                    try:
                        return migration.request('/status')
                    except OSError:
                        time.sleep(0.1)
                raise RuntimeError('isolated service socket did not become ready')
            # Rehearse the installed service and the exact deb migration.
            installed_version = subprocess.run(
                ['/usr/bin/nyanpasu-service', '--version'], capture_output=True, text=True, check=True,
            ).stdout
            installed_v1 = installed_version.splitlines()[0].split()[1].lstrip('v').startswith('1.')
            if not installed_v1:
                # A current workstation already has v2 installed. Rehearse its
                # existing owner binding without touching the host's binding.
                migration.migrate_binding(root / 'config', root / 'data')
            server = launch('/usr/bin/nyanpasu-service')
            real_run = subprocess.run
            restarts = 0
            unit = '[Service]\nExecStart=/usr/bin/nyanpasu-service ' + shlex.join(arguments)
            def service_manager(command, **kwargs):
                nonlocal server, restarts
                if command[:2] == ['systemctl', 'cat']:
                    return subprocess.CompletedProcess(command, 0, unit, '')
                if command[:2] == ['systemctl', 'is-active']:
                    return subprocess.CompletedProcess(command, 0 if server.poll() is None else 3)
                if command[:2] == ['systemctl', 'try-restart']:
                    server.terminate()
                    server.wait(timeout=10)
                    # Emulate systemd's KillMode=control-group, within this private /proc.
                    for proc in Path('/proc').iterdir():
                        if not proc.name.isdigit():
                            continue
                        try:
                            if (proc / 'exe').resolve() == root / 'bin/mihomo':
                                os.kill(int(proc.name), 15)
                        except (OSError, ProcessLookupError):
                            pass
                    Path('/run/nyanpasu_ipc.sock').unlink(missing_ok=True)
                    server = launch(binary('nyanpasu-service'))
                    restarts += 1
                    return subprocess.CompletedProcess(command, 0)
                return real_run(command, **kwargs)
            try:
                assert wait_ready()['version'].lstrip('v').startswith('1.' if installed_v1 else '2.')
                migration.request('/core/start', {'core_type': {'clash': 'mihomo'}, 'config_file': str(config)})
                assert migration.request('/status')['core_infos']['state'] == 'Running'
                assert migration.server_arguments(unit) == (root / 'config', root / 'data')
                with patch.object(migration.subprocess, 'run', side_effect=service_manager):
                    migration.migrate_installed_service()
                assert restarts == 1
                restored = migration.request('/status')
                assert restored['version'].startswith('2.')
                assert restored['core_infos']['state'] == 'Running'
                assert not migration.migrate_binding(root / 'config', root / 'data')
                binding = Path('/etc/nyanpasu-service/native-store-owner.json')
                assert binding.stat().st_mode & 0o777 == 0o600
                # A mismatched registration must not overwrite the owner binding.
                other = root / 'other-data'
                other.mkdir()
                os.chown(other, desktop_uid, desktop_gid)
                before = binding.read_bytes()
                try:
                    migration.migrate_binding(root / 'config', other)
                except RuntimeError:
                    pass
                else:
                    raise AssertionError('mismatched owner binding was accepted')
                assert binding.read_bytes() == before
                migration.request('/core/stop', {})
                env = dict(os.environ, NYANPASU_COMPAT_CONFIG=str(config),
                           NYANPASU_COMPAT_CONTROLLER='http://127.0.0.1:17892',
                           NYANPASU_COMPAT_MIHOMO=str(binary('mihomo').resolve()),
                           NYANPASU_ISOLATED_SMOKE='1',
                           NYANPASU_FAKEIP_SMOKE_SCRIPT=str(project / 'scripts/tests/fake-ip-smoke.py'))
                for test in ['packaged_service_accepts_existing_desktop_client',
                             'packaged_core_preserves_fake_ip_across_restart']:
                    subprocess.run([
                        str(Path(test_binary).resolve()), '--ignored', '--exact', test, '--nocapture',
                    ], env=env, check=True, timeout=60)
                print('Verified: migration, managed config snapshot, Fake-IP restart persistence, offline HTTPS, cleanup')
            except Exception:
                log.flush()
                log.seek(0)
                print(log.read()[-14000:], file=sys.stderr)
                raise
            finally:
                if server.poll() is None:
                    server.terminate()
                    try:
                        server.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        server.kill()
                        server.wait()


if __name__ == '__main__':
    if len(sys.argv) == 6 and sys.argv[1] == '--inside':
        inside(*sys.argv[2:])
    elif len(sys.argv) in [2, 3]:
        subprocess.run([
            'sudo', '-n', 'unshare', '--mount', '--pid', '--net', '--fork', '--mount-proc',
            sys.executable, str(Path(__file__).resolve()), '--inside',
            str(Path(sys.argv[1]).resolve()), os.readlink('/proc/self/ns/mnt'),
            os.readlink('/proc/self/ns/net'), str(Path(sys.argv[2]).resolve()) if len(sys.argv) == 3 else '-',
        ], check=True)
    else:
        raise SystemExit(__doc__)
