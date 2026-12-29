"""测试用的最小 DNS 报文编码器。"""

import struct


def query(host="target.test", kind=1, identifier=321):
    """递归查询。`kind` 是记录类型，1 为 A，28 为 AAAA。"""
    labels = b"" if host == "." else b"".join(bytes([len(label)]) + label.encode() for label in host.split("."))
    return struct.pack("!6H", identifier, 0x0100, 1, 0, 0, 0) + labels + struct.pack("!BHH", 0, kind, 1)


def record(kind, data, ttl=60):
    """名称指向首个问题的资源记录。"""
    return struct.pack("!3HIH", 0xC00C, kind, 1, ttl, len(data)) + data


def address(version=4, suffix=1, ttl=60):
    if version == 4:
        return record(1, bytes([192, 0, 2, suffix]), ttl)
    return record(28, bytes.fromhex("20010db8") + bytes(11) + bytes([suffix]), ttl)


def response(packet, answers, flags=0x8180):
    reply = bytearray(packet + b"".join(answers))
    struct.pack_into("!H", reply, 2, flags)
    struct.pack_into("!H", reply, 6, len(answers))
    return bytes(reply)
