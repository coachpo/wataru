# Linux IP 出口

普通 TCP 代理与端口映射不需要 TUN。单独的 `setup --udp` 提供按目标建立的数据报会话，也不需要虚拟网卡。只有 Mac 需要将完整 IPv4 / IPv6 包交给出口时，才在新版 Linux 出口启用 `--tun`。IP 包中的 UDP、QUIC 不依赖另行开启 `--udp`。旧版 TCP 出口不能接收这些新会话。

## 开启前

- 先按出口手册（软件包根目录的 `README.md`）核对系统要求并完成安装。
- 使用专用双栈 Linux 出口或独立网络空间，确认有可用的 IPv4 和 IPv6 出网路径。保留接口名 `twinferry0`、网段 `10.77.0.0/30`、`fd77:7477:696e::/126`，不得与现有地址、路由重叠。Linux 为 `.1`、`::1`，Mac 为 `.2`、`::2`。每个网络空间同时接待一个 IP 会话，独立 TCP / UDP 会话不占此位置。
- 需要 Linux TUN 驱动、可读写的 `/dev/net/tun`、`setcap` / `getcap`（Debian：`libcap2-bin`）、支持文件能力的安装目录。下文检查用到 `ip`、`sysctl`（Debian：`iproute2`、`procps`）。使用附带 NAT 工具还需要 Bash、`flock` 和支持 `inet` NAT 的 `nftables`。容器只给本出口映射 `/dev/net/tun` 并放行 `NET_ADMIN` 能力上限，不要使用宿主网络或共享本机命名空间。
- `--allow-target` 是内层 TCP 出口限制，不适用于 UDP 或完整 IP，也不约束其他独立 UU 映射。启用该限制时出口拒绝同时配置 UDP 或 TUN。IP 会话可访问 Linux 本机和允许转发的网络；如需进一步约束，在出口原有防火墙上明确配置 INPUT / FORWARD 策略。

## 准备转发与回程

由管理员在**出口所属的专用网络空间**检查转发：

```bash
sysctl net.ipv4.ip_forward net.ipv6.conf.all.forwarding
ip -4 route
ip -6 route
```

两项均须为 `1`。建议创建专用容器时传入 `--sysctl net.ipv4.ip_forward=1 --sysctl net.ipv6.conf.all.forwarding=1`，随容器销毁恢复。若独立 Linux 出口未准备好，先保存原有网络配置，再由管理员在该网络空间执行：

```bash
sysctl -w net.ipv4.ip_forward=1
sysctl -w net.ipv6.conf.all.forwarding=1
```

这些是全网络空间开关，TwinFerry **不自动更改**。[Linux IP Sysctl](https://docs.kernel.org/networking/ip-sysctl.html) 说明：切换 IPv4 转发会重置网络参数；IPv6 转发会影响路由通告的接收。依赖 RA 的接口请按出口网络配置保留正确的默认路由，不要在共享主机盲目开关。停用时由管理员恢复记录的原值及受影响的接口配置；若由原有路由服务管理，保持其设置不动。

选择一种回程：

1. **已有路由**：上游已能将两个客户端地址的回包路由到 Linux 时，保留原路由和防火墙，无需脚本。
2. **地址转换**：在无活动 IP 会话时安装独立的 `inet twinferry` 表。下例的 `eth0` 应替换为实际双栈出网接口。先检查现有防火墙，其他表仍可拒绝流量。

```bash
sudo bin/twinferry-tun-network up eth0
sudo bin/twinferry-tun-network status
```

工具通过 [nftables](https://netfilter.org/projects/nftables/manpage.html) 一次创建专用表，在指定网卡上只对来自 `twinferry0` 的两个客户端地址做 masquerade，放行既有连接的回包，拒绝经其他设备转发此接口的流量。不会清空系统规则。若需要保留原生 IPv6 地址、IPv4 和 IPv6 的上游接口不同或存在已有地址转换策略，使用管理员配置的路由和转发规则。

### 可选：随专用出口开机安装 NAT

仅手动执行 `up` 时，系统重启不会重新安装临时表。若出口使用 systemd 且已由管理员持久化转发配置，可选择[一次性系统服务](https://www.freedesktop.org/software/systemd/man/latest/systemd.service.html)负责 NAT。它与普通用户的 `twinferry.service` 不同，**不要让系统服务调用用户可写的文件**。由管理员将可信软件包中的 `bin/twinferry-tun-network` 安装为 `/usr/local/sbin/twinferry-tun-network`，脚本和所有父目录须由 root 持有且普通用户不可写。升级时同步更新此副本。

在 `/etc/systemd/system/twinferry-nat.service` 写入以下内容，替换 `eth0`：

```ini
[Unit]
Description=TwinFerry IP forwarding rules
Wants=network-online.target
After=network-online.target nftables.service

[Service]
Type=oneshot
RemainAfterExit=yes
CapabilityBoundingSet=CAP_NET_ADMIN
NoNewPrivileges=yes
ExecStart=/usr/local/sbin/twinferry-tun-network up eth0
ExecStop=/usr/local/sbin/twinferry-tun-network down

[Install]
WantedBy=multi-user.target
```

不要与手动安装重复。先断开 IP 会话，若已手动执行过 `up`，先执行相应的 `down`。然后由管理员运行 `systemctl daemon-reload` 和 `systemctl enable --now twinferry-nat.service`。建立 IP 会话前用 `systemctl status twinferry-nat.service` 和 `twinferry-tun-network status` 确认规则存在；用户服务和系统服务不会相互等待。

若防火墙重载删除了专属表，先停 IP 会话，再用 `systemctl restart twinferry-nat.service` 重新安装；手动管理时重跑 `up`。同名表仍存在时不会覆盖。

## 启动与诊断

以下命令从软件包根目录执行。只让专用服务用户组运行 helper，示例组名为 `twinferry`。软件包应由管理员安装，确认该组仅含运行出口的用户。不要向 `twinferry`、`uu-host` 或 `cloudflared` 授予网络管理能力。

```bash
sudo chown root:twinferry bin/twinferry-tun
sudo chmod 0750 bin/twinferry-tun
sudo setcap cap_net_admin=ep bin/twinferry-tun
getcap bin/twinferry-tun
```

用原服务用户运行 `bin/twinferry-tun --check`，检查设备、双栈转发和实际获得的 `CAP_NET_ADMIN`。成功时静默退出，不创建接口或验证外网连通性。

用原服务用户管理出口；若由 systemd 管理，先停对应服务，完成设置后由同一管理器启动。以下为内置管理方式：

```bash
bin/twinferry stop
bin/twinferry setup --tun --mtu 1280
bin/twinferry start
bin/twinferry doctor
bin/twinferry ip status
```

出口声明的能力不等同于当前可用的接口。客户端通过 TLS 和独立认证、发起 IP 会话后，服务端才运行 `twinferry-tun --mtu N`。helper 创建[非持久 TUN](https://docs.kernel.org/networking/tuntap.html)，配置地址和路由、释放进程能力，再报告就绪。未建立会话时没有 `twinferry0` 属正常情况。若接口无法创建，检查文件能力、容器设备、转发、地址冲突、另一会话占用和禁止提权的进程策略；不要改为以 root 运行整个服务。

协商 MTU 取双方允许的较小值，范围为 1280–9000 字节。使用默认 1280 起步；只有确认两端及其网络可承载时再提高。IP 分片作为独立包传输，重组由目标协议栈处理；保留路径 MTU 发现需要的 ICMP / ICMPv6。外层 TCP 的丢包重传会影响同一会话中的其他流量，断开后重新建立会话，不重放已发送的应用数据。

## 停用、升级与恢复

1. 断开 Mac 的 IP 会话，停用出口服务。helper 退出自动释放虚拟接口和对应的连接路由，包括异常退出。管理员准备的转发、回程规则独立于每次建链，重连不反复修改全局设置。
2. 手动安装的 NAT 表用 `sudo bin/twinferry-tun-network down` 停用。若由可选系统单元管理，改用 `sudo systemctl disable --now twinferry-nat.service`，卸载时一并移除对应单元和脚本副本并执行 `sudo systemctl daemon-reload`。工具按当前网络空间在 `/run` 下保存规则快照，忽略计数器变化；接口仍在使用、没有快照或规则已被外部修改时拒绝删除。出现冲突请对照 `sudo nft -asn list table inet twinferry` 和原配置人工确认，不要清空规则集。
3. 不再提供 IP 出口时执行 `bin/twinferry setup --no-tun`、`sudo setcap -r bin/twinferry-tun`，按上文恢复专用网络空间，再按需启动 TCP 服务。
4. 升级、回退或从 1.0.0 旧版切换时，软件包目录随之改变，而属主、权限和文件能力只属于原目录中的文件。先断开 IP 会话并停止服务，按出口手册切换安装，再对新目录的 `bin/twinferry-tun` 重新执行上文的 `chown`、`chmod`、`setcap` 和 `--check`。转发、NAT 规则和接口地址不随软件包改变，无需重做。确认不再使用旧目录后，用 `sudo setcap -r` 撤销其中 helper 的能力；仍保留它作为回退点时，退回后同样先用 `--check` 核对。
