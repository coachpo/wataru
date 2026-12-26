"""真实 TUN 实验的小型 ICMP 报文编码器；导入时不操作网络。"""

import ipaddress
import struct


SERVER = {4: "10.77.0.1", 6: "fd77:7761:7461:7275::1"}
CLIENT = {4: "10.77.0.2", 6: "fd77:7761:7461:7275::2"}


def checksum(data):
    if len(data) % 2:
        data += b"\x00"
    value = sum(item[0] for item in struct.iter_unpack("!H", data))
    while value >> 16:
        value = (value & 65535) + (value >> 16)
    return value ^ 65535


def pseudo(source, dest, protocol, length):
    addresses = ipaddress.ip_address(source).packed + ipaddress.ip_address(dest).packed
    fields = "!BBH" if len(addresses) == 8 else "!I3xB"
    return addresses + struct.pack(fields, *(
        (0, protocol, length) if len(addresses) == 8 else (length, protocol)
    ))


def packet(source, dest, protocol, data, *, flags_offset=0):
    addresses = ipaddress.ip_address(source).packed + ipaddress.ip_address(dest).packed
    if len(addresses) == 8:
        head = struct.pack("!BBHHHBBH", 0x45, 0, len(data) + 20, 42,
                           flags_offset, 64, protocol, 0) + addresses
        return head[:10] + struct.pack("!H", checksum(head)) + head[12:] + data
    return struct.pack("!IHBB", 6 << 28, len(data), protocol, 64) + addresses + data


def unpack(data, version):
    assert data[0] >> 4 == version
    if version == 4:
        size = (data[0] & 15) * 4
        assert size >= 20 and checksum(data[:size]) == 0
        assert int.from_bytes(data[2:4], "big") == len(data)
        source, dest, protocol = data[12:16], data[16:20], data[9]
    else:
        size = 40
        assert int.from_bytes(data[4:6], "big") == len(data) - size
        source, dest, protocol = data[8:24], data[24:40], data[6]
    return str(ipaddress.ip_address(source)), str(ipaddress.ip_address(dest)), protocol, data[size:]


def request(version: int, payload: bytes) -> bytes:
    source, dest = CLIENT[version], SERVER[version]
    protocol = 1 if version == 4 else 58
    message = struct.pack("!BBHHH", 8 if version == 4 else 128, 0, 0, 73, 1) + payload
    header = b"" if version == 4 else pseudo(source, dest, protocol, len(message))
    message = message[:2] + struct.pack("!H", checksum(header + message)) + message[4:]
    return packet(source, dest, protocol, message)


def verify(response: bytes, version: int, payload: bytes) -> None:
    source, dest, protocol, message = unpack(response, version)
    assert (source, dest) == (SERVER[version], CLIENT[version])
    assert protocol == (1 if version == 4 else 58)
    assert message[:2] == bytes([0 if version == 4 else 129, 0])
    assert message[4:] == struct.pack("!HH", 73, 1) + payload
    header = b"" if version == 4 else pseudo(source, dest, protocol, len(message))
    assert checksum(header + message) == 0
