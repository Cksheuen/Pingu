#!/usr/bin/env python3
"""SSH stdio connector to the VPS-owned userspace mesh SOCKS endpoint.

Runs on the VPS through SSH ProxyCommand. Opens no listener on the host or VPS.
The existing sidecar verifies that the destination is a current mesh peer.
"""
import argparse
import ipaddress
import json
import os
from pathlib import Path
import socket
import stat
import struct
import sys
import threading


def private_json(path):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(fd) as stream:
        info = os.fstat(stream.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_mode & 0o077 or info.st_uid != os.geteuid():
            raise ValueError("private state required")
        value = stream.read(16385)
        if len(value) > 16384:
            raise ValueError("state too large")
        return json.loads(value)


def target(address, port):
    ip = ipaddress.ip_address(address)
    if not isinstance(ip, ipaddress.IPv4Address) or ip not in ipaddress.ip_network('100.64.0.0/10'):
        raise ValueError("mesh IPv4 address required")
    if not 1 <= port <= 65535:
        raise ValueError("invalid port")
    return ip.packed + struct.pack('!H', port)


def receive(sock, length):
    result = b''
    while len(result) < length:
        chunk = sock.recv(length - len(result))
        if not chunk:
            raise OSError("mesh connection closed")
        result += chunk
    return result


def connect(sock, token, address, port):
    destination = target(address, port)
    password = token.encode('ascii')
    if not 1 <= len(password) <= 255:
        raise ValueError("invalid mesh credential")
    sock.sendall(b'\x05\x01\x02')
    if receive(sock, 2) != b'\x05\x02':
        raise OSError("mesh authentication required")
    sock.sendall(b'\x01\x05pingu' + bytes([len(password)]) + password)
    if receive(sock, 2) != b'\x01\x00':
        raise OSError("mesh authentication failed")
    sock.sendall(b'\x05\x01\x00\x01' + destination)
    header = receive(sock, 4)
    if header[:3] != b'\x05\x00\x00':
        raise OSError("mesh peer unavailable")
    if header[3] == 1:
        receive(sock, 6)
    elif header[3] == 4:
        receive(sock, 18)
    elif header[3] == 3:
        receive(sock, receive(sock, 1)[0] + 2)
    else:
        raise OSError("invalid SOCKS response")


def bridge(sock, source, output):
    def upload():
        try:
            while True:
                chunk = os.read(source.fileno(), 65536)
                if not chunk:
                    break
                sock.sendall(chunk)
            sock.shutdown(socket.SHUT_WR)
        except OSError:
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
    threading.Thread(target=upload, daemon=True).start()
    while True:
        chunk = sock.recv(65536)
        if not chunk:
            return
        output.write(chunk)
        output.flush()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('address')
    parser.add_argument('port', type=int)
    args = parser.parse_args()
    try:
        target(args.address, args.port)
        launch = private_json('/etc/pingu-mesh-peer.json')
        ready = private_json('/run/pingu-mesh-peer/ready.json')
        port = ready['socks_port']
        if ready.get('protocol') != 1 or type(port) is not int or not 1 <= port <= 65535:
            raise ValueError('invalid readiness')
        with socket.create_connection(('127.0.0.1', port), timeout=15) as sock:
            connect(sock, launch['api_token'], args.address, args.port)
            sock.settimeout(None)
            bridge(sock, sys.stdin.buffer, sys.stdout.buffer)
        return 0
    except (OSError, ValueError, KeyError, TypeError):
        print('Pingu developer transport unavailable', file=sys.stderr)
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
