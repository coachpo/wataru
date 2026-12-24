# 旧 UU 主机上传压力与时延 · 2026-12-24

与[完整 UU 验收](uu.md)分开记录。实测为 OrbStack Linux arm64 7.2.12，Rust 1.100.1，Python 3.11.2，独立 `--network none` 容器中的真实回环版主控、主机、合成账号服务和 TURN。没有修改历史主机、测试断言、系统网卡或外部网络。

| release 构件 | SHA-256 |
|---|---|
| 历史主机，标签 `legacy/uu-transport/v0.1.0` | `18198d4fa16a9d9d70fc562e214142b8367948671a4932b10e16219106017709` |
| 对照主控，已支持可选流控但没有自适应排队 | `2916941d6b6486e6254c6aa7cea1720849433d4142dfde13233ddb7a165b4168` |
| 本次主控，未获授信时采用自适应排队 | `6d0b0d0ee7caf59c38b43792591fd4c5ae453838fae0ead1104e5b01851945cf` |
| 支持流控的对照主机 | `8ba6a439ae0b4b2f243f92453159d03d6e8986160360076f7e0246826f956718` |

## 问题与决策

旧主机的 [TCP 转发](../../transports/uu/crates/uu-mapping/src/relay.rs)先尝试直写，没有写完的部分进队列。历史版每流默认 4 MiB，不能向主控报告目标实际写入量。容器设置 `--sysctl net.ipv4.tcp_wmem="4096 16384 65536"` 时，24 MiB 上传有时会收到空应答，旧主机报告 `last_failure=overflow`。一次失败样本中，目标接受端观测到 78 次超过 15 ms 的读取间隔，共约 3259 ms；典型间隔约 41 ms，每次收到 65,483 字节。

独立 TCP 对照保留相同发送缓冲、非阻塞发送、TCP_NODELAY 和一个持续读取的合成目标。8 MiB 以 16 KiB 直写耗时 7 ms；模拟积压后每次尝试最多 256 KiB 时为 2966 ms，其中等待可写 71 次、共约 2949 ms，`TCP_INFO` 样本显示 `snd_mss=65483`、`unacked=1`。只在另一次诊断对照中让接收端逐读请求 QUICKACK，耗时 8 ms。说明该环境下延迟确认会加剧积压；不能假定用户的任意目标允许设置 QUICKACK。

只改变主控端 DATA 读取块大小不能可靠消除溢出。临时原型的 4/16/24/60 KiB 四组 24 MiB 直连子用例分别通过 2/6、3/6、4/6、4/5。改为固定 32 KiB 的 FILE 排队上限又使单向延迟 75 ms 的 TURN/UDP 2 MiB 上传耗时从约 4.7 秒升至约 10 秒。未采用这两种改法。

[当前实现](../../transports/uu/crates/uu-rtc/src/sctp.rs)按每个主控关联维护上传预算。只有普通成功 SYN_ACK 才启用；已协商写入额度的新主机继续原有逻辑，作为被控端时的发送策略不变。以一帧为起点，在至少一个最短 RTT、且不少于既有 6 ms 排队分辨率的窗口中，按 SCTP 累计确认的包序号增量和完整包载荷估计带宽。取两倍带宽时延积为[发送高水位](../../transports/uu/crates/uu-rtc/src/channel.rs)候选，保留本代已观测最大值且不超过 1 MiB。低水位设为其一半，使在途数据仍约有一轮 RTT 时能补充发送。这个估计不改变协议、不会重放字节，也**不是目标端的写入或消费确认**。

## 实测结果与边界

- `cargo fmt --all -- --check`、`cargo clippy --locked -p uu-rtc -p uu-wire --all-targets -- -D warnings`、`cargo test --locked -p uu-rtc -p uu-wire --all-targets`：30/30 通过。覆盖握手分类、短 RTT 的集中 ACK、序号回绕、高 RTT 窗口增长、代次隔离；另以真实 ICE 双端协商 4096 字节消息上限，连续发送 1 MiB，逐字节比对分块和 FIN，取消两端驱动。
- 保留上述 64 KiB 发送缓冲环境，用原样 [client.py](../../transports/uu/tests/client.py) 的 `traffic` 各跑一轮，均通过原有的 24 MiB 单向上传摘要、双向并发、慢读、半关闭和短连接检查。直连、TURN/UDP、TURN/TCP、TURN/TLS 的上传步骤分别约 10.6、0.7、0.7、7.9 秒；该步计时不拆出载荷准备和调度。旧主机 `legacy` 单次 SYN 和 `frozen --route tcp` 断线恢复、新主机 `credit` 独立流背压也分别通过。
- 按 [lab.py](../../transports/uu/tests/lab.py) 的 `distant` 给主控端至 TURN/UDP 增加单向 75 ms 延迟，使用常规缓冲。两个独立容器按对照→当前、当前→对照交错，各占 4 个 CPU 的调度集合。每组新建会话，同代连续上传两次 4 MiB，检查字节数和 SHA-256。对照 10.312/7.838/7.688/7.960 秒，中位 7.899 秒；当前 8.362/6.761/7.462/7.658 秒，中位 7.560 秒。未再观察到固定小队列导致的吞吐减半；样本不能推断公网速率或给出性能承诺。
- **旧端仍有限制**：相同 64 KiB 压力下，额外让目标先停读 1500 ms 再读时，本次主控向旧主机的 24 MiB 上传仍有一次 `AssertionError: 1 of 1 failed`，主机为 `overflow`，未收到完整摘要。同一主控经已协商额度的新主机在该场景约 13.784 秒通过。不能把普通流量验证通过理解为旧主机任意慢写可用；需要可靠的上传背压时请升级主机和主控端，并检查[逐流协商结果](../../transports/uu/docs/transport-contract.md#twinferry-可选的上传流控)。

## 复现

按[离线检查说明](../../transports/uu/docs/testing.md)准备两个独立主机、主控和 relay-fixture。在一次性容器中切换到 `transports/uu`，设置 `CLIENT`、`HOST`、`RELAY` 为本次回环测试程序的绝对路径；不能用实际发行版账号或服务。

```bash
for route in direct udp tcp tls; do
  python3 -IB tests/client.py traffic --route "$route" --host "$HOST" --client "$CLIENT" --relay "$RELAY" || exit 1
done
python3 -IB tests/client.py frozen --route tcp --host "$HOST" --client "$CLIENT" --relay "$RELAY"
```

长 RTT 对照用常规缓冲；慢目标反例用上述 64 KiB 发送缓冲，并将下例 `far` 改为 `slow`，其余条件不变。反例不保证每次复现，出现失败时保留该轮输出。

```bash
python3 -IB - "$HOST" "$CLIENT" "$RELAY" far <<'PY'
import contextlib, hashlib, sys, tempfile, time
from pathlib import Path
sys.path.insert(0, str(Path("tests").resolve()))
from client import detour, distant
from lab import Client, Lab, LO, Target, everything, isolated, pattern
isolated()
far = sys.argv[4] == "far"
with tempfile.TemporaryDirectory() as work, contextlib.ExitStack() as stack:
    lab = Lab(stack, Path(work), *map(Path, sys.argv[1:4]), route="udp" if far else "direct")
    if far:
        detour(lab, lambda server: distant(stack, server, 0.075))
    lab.start_host()
    lab.sign_in()
    target = Target().start(stack)
    client = Client(lab, "--device", "host", "--target", f"{LO}:{target.port}")
    session = client.connected()
    assert session["route"] == lab.route
    data = pattern((4 if far else 24) << 20, 7)
    digest = hashlib.sha256(data).hexdigest()
    for i in range(2 if far else 1):
        key = f"test{i}"
        start = time.monotonic()
        with client.dial(f"sink {key} {len(data)} {0 if far else 1500}") as stream:
            stream.sendall(data)
            reply = everything(stream)
        print(time.monotonic() - start, lab.host_status()["streams"])
        assert reply == f"{len(data)}\n".encode() and target.received.get(key) == (len(data), digest)
        assert client.current()["generation"] == session["generation"]
        client.idle()
    client.finish()
    assert not lab.accounts.errors and not lab.rooms.errors
PY
```
