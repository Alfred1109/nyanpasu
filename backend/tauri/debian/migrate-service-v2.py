#!/usr/bin/env python3
"""Migrate an existing system service's desktop owner when configuring the deb."""
import http.client
import json
import os
from pathlib import Path
import pwd
import shlex
import socket
import stat
import subprocess
import tempfile
import time

SERVICE = 'elaina-nyanpasu-service.service'
BINDING_DIR = Path('/etc/nyanpasu-service')
IPC_SOCKET = '/run/nyanpasu_ipc.sock'


def server_arguments(unit):
    """Honor systemctl cat order, including an ExecStart reset in a drop-in."""
    command = None
    logical = unit.replace('\\\n', ' ')
    for line in logical.splitlines():
        line = line.strip()
        if line.startswith('ExecStart='):
            command = shlex.split(line.split('=', 1)[1])
    if not command:
        raise RuntimeError('existing service has no ExecStart command')
    if Path(command[0]).name != 'nyanpasu-service' or command[1:2] != ['server']:
        raise RuntimeError('existing service does not run the expected server')
    values = {}
    for flag in ['--nyanpasu-config-dir', '--nyanpasu-data-dir']:
        for index, arg in enumerate(command):
            if arg == flag and index + 1 < len(command):
                values[flag] = Path(command[index + 1])
            elif arg.startswith(flag + '='):
                values[flag] = Path(arg.split('=', 1)[1])
        if flag not in values or not values[flag].is_absolute():
            raise RuntimeError(f'cannot resolve {flag} from the existing service')
    return values['--nyanpasu-config-dir'], values['--nyanpasu-data-dir']


def migrate_binding(config, data):
    config, data = config.resolve(strict=True), data.resolve(strict=True)
    if not config.is_dir() or not data.is_dir():
        raise RuntimeError('desktop configuration and data must be directories')
    owner = pwd.getpwuid(data.stat().st_uid)
    if owner.pw_uid == 0 or config.stat().st_uid != owner.pw_uid:
        raise RuntimeError('desktop configuration and data must belong to the same non-root user')
    binding = {'data_dir': str(data), 'owner': {'uid': owner.pw_uid, 'gid': owner.pw_gid}}
    BINDING_DIR.mkdir(mode=0o755, parents=True, exist_ok=True)
    metadata = BINDING_DIR.lstat()
    if not stat.S_ISDIR(metadata.st_mode) or metadata.st_uid != 0 or metadata.st_mode & 0o022:
        raise RuntimeError('service configuration directory has unsafe ownership or permissions')
    target = BINDING_DIR / 'native-store-owner.json'
    if target.exists() or target.is_symlink():
        metadata = target.lstat()
        if (not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != 0
                or metadata.st_mode & 0o022 or metadata.st_nlink != 1):
            raise RuntimeError('existing service owner binding has unsafe ownership or permissions')
        if json.loads(target.read_text()) != binding:
            raise RuntimeError('existing service owner binding does not match its registered desktop')
        return False
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(mode='w', dir=BINDING_DIR, delete=False) as stream:
            temporary = Path(stream.name)
            json.dump(binding, stream)
            stream.flush()
            os.fsync(stream.fileno())
        temporary.replace(target)
        fd = os.open(BINDING_DIR, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)
    print(f'Nyanpasu: bound service data to desktop user {owner.pw_name}')
    return True


def request(route, body=None):
    connection = http.client.HTTPConnection('localhost', timeout=15)
    transport = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    transport.settimeout(15)
    transport.connect(IPC_SOCKET)
    connection.sock = transport
    try:
        payload = None if body is None else json.dumps(body)
        connection.request('GET' if body is None else 'POST', route, payload,
                           {} if body is None else {'Content-Type': 'application/json'})
        response = connection.getresponse()
        envelope = json.loads(response.read())
        if response.status != 200 or envelope.get('code') != 'Ok':
            raise RuntimeError(f'service {route} failed: {envelope.get("msg", response.status)}')
        return envelope.get('data')
    finally:
        connection.close()


def migrate_installed_service():
    unit = subprocess.run(['systemctl', 'cat', SERVICE], text=True, capture_output=True)
    if unit.returncode:
        return  # Fresh installations register a service from the desktop settings.
    config, data = server_arguments(unit.stdout)
    active = subprocess.run(['systemctl', 'is-active', '--quiet', SERVICE]).returncode == 0
    previous = request('/status') if active else None
    core = previous.get('core_infos', {}) if previous else {}
    was_running = core.get('state') == 'Running'
    if was_running and core.get('type') not in [{'clash': 'mihomo'}, {'clash': 'mihomo-alpha'}]:
        raise RuntimeError('switch the running service core to Mihomo before upgrading to service v2')
    migrate_binding(config, data)
    if not active:
        return  # Preserve an intentionally stopped service.
    subprocess.run(['systemctl', 'try-restart', SERVICE], check=True)
    status = None
    for _ in range(100):
        try:
            status = request('/status')
            if status['version'].lstrip('v').startswith('2.'):
                break
        except (OSError, ValueError, RuntimeError):
            pass
        time.sleep(0.1)
    else:
        raise RuntimeError('updated service did not become ready')
    if was_running and status['core_infos']['state'] != 'Running':
        request('/core/start', {'core_type': core['type'], 'config_file': core['config_path']})
    print('Nyanpasu: service v2 migration complete')


if __name__ == '__main__':
    migrate_installed_service()
