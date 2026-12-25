"""A Swift-controlled synthetic TUN peer; fd 0 is a private socketpair, not a network device."""
import importlib.util
import json
from pathlib import Path
import socket
import sys
import time

spec = importlib.util.spec_from_file_location('frames', Path(__file__).with_name('utun.py'))
frames = importlib.util.module_from_spec(spec)
spec.loader.exec_module(frames)


def publish(name, obj):
    tmp = Path(name + '.tmp')
    tmp.write_text(json.dumps(obj))
    tmp.replace(name)


def wait(name):
    until = time.monotonic() + 20
    while not Path(name).exists():
        assert time.monotonic() < until, 'driver coordination timed out'
        time.sleep(0.02)


with socket.socket(fileno=0) as dev, frames.endpoint(b'A') as a, frames.endpoint(b'B') as b:
    dev.settimeout(8)
    publish('ports', [a.port, b.port])
    for step, expected in enumerate((b'A', b'B', b'')):
        wait('start-' + str(step))
        if step == 0:
            fake = frames.query(dev, False)
        conn = frames.Flow(48000 + step, fake)
        message = b'flow-' + bytes([step])
        frames.exercise(dev, [(conn, message)])
        assert conn.received == (expected + message if expected else b'')
        assert len(a.calls) == 1 and len(b.calls) == min(step, 1)
        assert all(t == ('app.test', 443) for t in a.calls + b.calls)
        publish('done-' + str(step), True)
    wait('finished')
