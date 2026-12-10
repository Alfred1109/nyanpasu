#!/usr/bin/env python3
"""Offline real-core checks; invoked only by the private service smoke namespace."""
import http.client
import http.server
import json
import os
from pathlib import Path
import select
import socket
import socketserver
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request


def port(udp=False):
    with socket.socket(type=socket.SOCK_DGRAM if udp else socket.SOCK_STREAM) as s:
        s.bind(('127.0.0.1', 0))
        return s.getsockname()[1]


def query(dns_port, domain, qtype):
    tx = 4729
    qname = b''.join(bytes([len(label)]) + label.encode() for label in domain.split('.')) + b'\0'
    packet = struct.pack('!6H', tx, 0x100, 1, 0, 0, 0) + qname + struct.pack('!HH', qtype, 1)
    with socket.socket(type=socket.SOCK_DGRAM) as s:
        s.settimeout(2)
        s.sendto(packet, ('127.0.0.1', dns_port))
        data, _ = s.recvfrom(4096)
    assert struct.unpack('!H', data[:2])[0] == tx and data[3] & 15 == 0
    def skip_name(offset):
        while data[offset]:
            if data[offset] & 0xc0 == 0xc0:
                return offset + 2
            offset += data[offset] + 1
        return offset + 1
    offset = skip_name(12) + 4
    for _ in range(struct.unpack('!H', data[6:8])[0]):
        offset = skip_name(offset)
        kind, _, _, size = struct.unpack('!HHIH', data[offset:offset + 10])
        offset += 10
        if kind == qtype:
            return socket.inet_ntop(socket.AF_INET6 if kind == 28 else socket.AF_INET,
                                    data[offset:offset + size])
        offset += size
    raise AssertionError('No fake address in DNS response')


def main(config_path, binary):
    # Never run this against a host network or service socket.
    assert os.environ.get('NYANPASU_ISOLATED_SMOKE') == '1'
    with tempfile.TemporaryDirectory(prefix='fake-ip-smoke-') as temporary:
        root = Path(temporary)
        root.chmod(0o700)
        cert, key = root / 'cert.pem', root / 'key.pem'
        subprocess.run(['openssl', 'req', '-x509', '-newkey', 'rsa:2048', '-nodes',
                        '-keyout', str(key), '-out', str(cert), '-days', '1',
                        '-subj', '/CN=*.persistence.test', '-addext',
                        'subjectAltName=DNS:*.persistence.test'],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
        class Target(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(204)
                self.end_headers()
            def log_message(self, *_):
                pass
        target = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Target)
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(cert, key)
        target.socket = context.wrap_socket(target.socket, server_side=True)
        class Proxy(socketserver.StreamRequestHandler):
            def handle(self):
                first = self.rfile.readline().decode().strip()
                if first not in ['CONNECT a.persistence.test:443 HTTP/1.1',
                                 'CONNECT b.persistence.test:443 HTTP/1.1']:
                    return
                while self.rfile.readline().strip():
                    pass
                with socket.create_connection(('127.0.0.1', target.server_port), timeout=5) as upstream:
                    self.wfile.write(b'HTTP/1.1 200 Connection Established\r\n\r\n')
                    self.wfile.flush()
                    pair = [self.connection, upstream]
                    while True:
                        ready, _, _ = select.select(pair, [], [], 5)
                        if not ready:
                            return
                        for source in ready:
                            data = source.recv(65536)
                            if not data:
                                return
                            (upstream if source is self.connection else self.connection).sendall(data)
        class ProxyServer(socketserver.ThreadingTCPServer):
            daemon_threads = True
        proxy = ProxyServer(('127.0.0.1', 0), Proxy)
        for server in [target, proxy]:
            threading.Thread(target=server.serve_forever, daemon=True).start()
        core = None
        def stop():
            nonlocal core
            if core and core.poll() is None:
                core.terminate()
                try:
                    core.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    core.kill()
                    core.wait(timeout=3)
            core = None
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            for persistence in [False, True]:
                home = root / str(persistence)
                home.mkdir()
                cfg = json.loads(Path(config_path).read_text())
                assert cfg['profile']['store-fake-ip'] is True
                cfg['profile']['store-fake-ip'] = persistence
                mixed, controller, dns_port = port(), port(), port(True)
                cfg.update({'mixed-port': mixed, 'external-controller': f'127.0.0.1:{controller}',
                            'ipv6': True, 'tun': {'enable': False}})
                cfg['dns']['listen'] = f'127.0.0.1:{dns_port}'
                cfg['proxies'][0]['port'] = proxy.server_address[1]
                config = home / 'config.json'
                def start():
                    nonlocal core
                    config.write_text(json.dumps(cfg))
                    log = (home / 'core.log').open('a')
                    core = subprocess.Popen([binary, '-d', str(home), '-f', str(config)],
                                            stdout=log, stderr=log,
                                            env=dict(os.environ, SKIP_SYSTEM_IPV6_CHECK='true'))
                    log.close()
                    for _ in range(80):
                        assert core.poll() is None, 'isolated core exited'
                        try:
                            opener.open(f'http://127.0.0.1:{controller}/version', timeout=.2).close()
                            query(dns_port, 'ready.persistence.test', 1)
                            return
                        except (OSError, AssertionError):
                            time.sleep(.05)
                    raise AssertionError('isolated core not ready')
                def https(domain, address):
                    resolved = f'[{address}]' if ':' in address else address
                    return subprocess.run(['curl', '--silent', '--noproxy', '', '--proxy',
                        f'socks5://127.0.0.1:{mixed}', '--resolve', f'{domain}:443:{resolved}',
                        '--cacert', str(cert), '--max-time', '5', '-o', '/dev/null',
                        '-w', '%{http_code}', f'https://{domain}/'], capture_output=True, text=True, timeout=8)
                start()
                addresses = {(domain, kind): query(dns_port, domain, kind)
                             for domain in ['a.persistence.test', 'b.persistence.test'] for kind in [1, 28]}
                response = https('b.persistence.test', addresses['b.persistence.test', 28])
                assert response.returncode == 0 and response.stdout == '204'
                if persistence:
                    # Client preflight must not lock up or alter a live persistent cache.
                    cache = home / 'cache.db'
                    before = cache.stat().st_mtime_ns
                    checked = subprocess.run([binary, '-t', '-d', str(home), '-f', str(config)],
                                             capture_output=True, timeout=4)
                    assert checked.returncode == 0 and cache.stat().st_mtime_ns == before
                    assert https('b.persistence.test', addresses['b.persistence.test', 28]).stdout == '204'
                stop()
                start()
                # Use the browser's old address BEFORE refreshing its DNS mapping.
                response = https('b.persistence.test', addresses['b.persistence.test', 28])
                assert (response.returncode == 0 and response.stdout == '204') == persistence
                restored = {(domain, kind): query(dns_port, domain, kind)
                            for domain in ['b.persistence.test', 'a.persistence.test'] for kind in [28, 1]}
                assert (restored == addresses) == persistence
                stop()
                if persistence:
                    # Keep generated guards while simulating an absent IPv6 fake pool.
                    cfg['dns'].pop('fake-ip-range6')
                    start()
                    assert https('b.persistence.test', 'fd12:3456::13').returncode != 0
                    stop()
                    assert 'match IPCIDR(fd12:3456::/64) using REJECT' in (home / 'core.log').read_text()
                print(f'Fake-IP persistence={persistence}: restart, cached IPv6 HTTPS, and reverse-order DNS verified')
        finally:
            stop()
            for server in [proxy, target]:
                server.shutdown()
                server.server_close()
        print('Verified: configured-range orphan guard; all temporary cores and listeners stopped')


if __name__ == '__main__':
    main(*sys.argv[1:])
