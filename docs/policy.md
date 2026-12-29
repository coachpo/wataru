# 智能分流与规则库

> **读取时机**：改动规则语义、优先级、地址投影、数据源或导入导出之前
> **适用路径**：`core/crates/policy/**`、`core/resources/rules/**`、`hosts/fetch/**`、`apps/macos/Sources/Wataru/Policy/**`

先选[接管方式](../apps/macos/docs/capture.md)，再选业务策略。策略只决定目标直连、代理还是拒绝，代理的目标从哪里出去由[默认出口](routing.md#默认出口)决定，两者可以分别更换。系统代理、手动代理、透明代理和远端 IP 隧道的可见信息不同。开启 TUN 不等于把所有连接都交给出口；手动监听开启也不等于其他应用已经使用它。

本页介绍**入口内部**规则。[本地 TUN](local-tun.md#分流与交接)先在工作区选择已有入口、直连或拒绝；可使用[推荐及用户订阅](rule-sources.md)，其默认策略、跨入口选择和未识别来源处理不同。两种策略不能互相覆盖。

## 选择策略

| 模式 | 没有命中用户规则时 |
|---|---|
| 智能分流 `smart`（默认） | 内网、中国大陆域名和地址直连；已识别的境外目标使用代理。未知目标采用 `unknownAction`，默认为 `auto`。 |
| 全局代理 `proxy` | 除必要的系统及防循环排除项，已接管的流量走代理。若要继续直连特定内网，请添加直连规则。 |
| 自动代理 `auto` | 内网直连，其他目标优先直连。只在允许的 TCP 建链失败且还未发送业务数据时尝试代理。 |
| 自定义规则 `custom` | 内网直连，其他目标采用 `defaultAction`，默认为 `proxy`。 |
| 全局直连 `direct` | 普通目标从本地访问。此模式不删除用户规则，也不替代停止接管。 |

组件自身通信、本机回环及必要的系统保留地址优先于所有用户规则。随后按列表从上到下，采用第一条已启用的匹配规则。**明确的直连不会自动转为代理，明确的代理也不会因线路不可用而降为直连。** 规则指定了出口或线路时，只从那里出去，不受默认出口的选择和锁定影响；没有指定时跟随默认出口，更换默认出口之后的新连接随之改变。

**拒绝**的目标不会被解析，也不连接任何地方：SOCKS5 应答 `0x02`，HTTP 和 CONNECT 应答 403，透明代理直接结束这条流。它不是故障，不会因此换线或直连。

默认出口是「本机直连」时，表中的模式不起作用，没有命中用户规则的目标都直连，用户规则照常生效。写明代理却没有指定出口的规则使用保留的远端选择，没有任何远端出口时配置不能启动，界面指出是哪一条规则。

智能模式在用户规则之后先检查局域网、私有地址和内网名称，再按大陆 GeoSite、境外 GeoSite、大陆 GeoIP、境外 GeoIP 的顺序匹配。因而大陆网站使用境外 CDN 和境外网站使用大陆 CDN 时，已知的域名分类优先于公共 IP 的位置。没有域名时不从共享 IP 还原域名。没有 IP 时也不为分类额外做一次本地 DNS 查询。名称解析位置和切网失效规则见 [DNS](dns.md)。

普通 TCP 的 `auto` 不重放 HTTP 请求，不根据 HTTP 状态码、证书或身份错误绕过用户选择。临时路径只用于 `auto`，按当前网络、应用、协议、目标和端口隔离。在「临时路径」可清除或固定为明确规则。代理线路如何选择与故障归因见[线路管理](transports.md)。

## 编辑、预览与导出

在[控制台](../apps/macos/docs/operations.md#管理规则)的「分流与规则」编辑草稿。可从「连接」按目标或来源应用创建规则，调整顺序、开关、编辑或删除。冲突提示指出重叠部分采用哪条规则，不会代替用户改顺序。预览可输入域名或 IP 及可选应用标识；它用与实际运行相同的运行安排显示草稿的命中项、动作和可以使用的线路，不拨号，也不预测线路此刻是否可用。保存并应用后，在实际连接中核对路径。

导入和导出使用下列 JSON 结构。用户规则有唯一的非空字符串 `id`，`enabled` 为布尔值，`action` 可以是 `direct`、`proxy` 或 `reject`；`defaultAction` 与 `unknownAction` 还可设为 `auto`。代理规则可加字符串 `endpointID` 或 `routeID`，含义是当前配置中的标识，不是显示名称，都不写就跟随默认出口。跨设备导入时须重新核对。导入策略不会导入凭据、DNS、接管配置或临时学习结果。

```json
{
  "mode": "smart",
  "defaultAction": "proxy",
  "unknownAction": "auto",
  "rules": [
    { "id": "local-dev", "enabled": true, "type": "suffix", "value": "dev.example", "action": "direct" },
    { "id": "remote-api", "enabled": true, "type": "domain", "value": "api.example.org", "action": "proxy" }
  ]
}
```

| `type` | `value` 与匹配语义 |
|---|---|
| `app` | 系统提供的应用签名标识，区分大小写。无法取得时不猜测。 |
| `domain` | 完整域名，不含协议、路径和端口。按 IDNA 的 ASCII 形式比较，不区分大小写或末尾的根点。 |
| `suffix` | 域名自身与其子域。写 `example.org`，不用 `*`；不会匹配 `notexample.org`。 |
| `ip` | 单个 IPv4 或 IPv6 地址；IPv4-mapped IPv6 与对应的 IPv4 视为同一目标。 |
| `cidr` | IPv4 或 IPv6 前缀，例如 `192.168.10.0/24` 或 `fd12:3456::/48`。 |
| `geosite` | 域名集合：`cn` 或 `foreign`。 |
| `geoip` | 双栈 IP 集合：`cn` 或 `foreign`。未收录的地址不因缺少大陆记录就推断为境外。 |

命令行客户端使用单条通用 TCP 线路。默认将代理请求交给出口；要按规则分流，添加 `--policy-file /path/to/policy.json`。**固定 TCP 的业务目标始终相对于出口**，例如 `--target 127.0.0.1:8080` 不会指向运行入口的电脑。线路拨号、出口身份检查和主动链路诊断也不是普通业务请求。

## 接管边界

- 选择透明代理时，按系统实际提供的应用标识、目标名称和地址处理。独立 DNS 代理需另行选择。手动/系统代理连接一般不提供可靠的来源应用标识。不解析 HTTPS 路径，不做中间人解密。
- 透明 UDP 不具备 TCP 建链语义，`auto` 使用直接路径，不复制或重放数据报。远端 IP 隧道只能事先投影地址规则；`auto` 对投影的 IP 目标按进入隧道处理，不在虚拟接口中重新选择路径。应用、域名、GeoSite、拒绝以及按目标指定出口或线路的规则无法表示为普通系统 IP 路由，按需求选择透明代理或本地 TUN 的已接管范围。
- 远端 IP 隧道投影需要排除防循环地址，并纳入指定的隧道 DNS 地址。DNS 不能与排除项、回环或保留地址重叠。系统路由按 IP 而非端口生效，指定解析器的同地址其他流量也走隧道。大规模地址规则需由系统接受，不能把生成路由表当作系统已完成接管。详见[系统扩展](../apps/macos/docs/extensions.md)。
- 若有效的 IP、CIDR 或 GeoIP 规则强制代理防循环排除项（`ERR_POLICY_BYPASS_ROUTE`），或强制直连隧道 DNS 地址（`ERR_POLICY_DNS_ROUTE`），Wataru 拒绝该投影，不会暗中改道。可换用其他解析器，或将必要的端点直连、DNS 代理例外放在相应网段规则之前。默认智能分类不属于用户强制规则。

## 数据来源和更新

应用内置[离线快照](../core/resources/rules/database.json)，无需联网初始化。在「分流规则 → 规则库」查看版本或点「在线更新」。公开更新源是 [Loyalsoldier/v2ray-rules-dat 的 GitHub Releases](https://github.com/Loyalsoldier/v2ray-rules-dat/releases)。控制组件需要能直接访问 GitHub API 和发行件下载地址，更新不使用系统、环境变量或 Wataru 自身的代理设置。版本、各组和来源摘要一起保存；不能将这些分类当作网站所在地、CDN 实际机房或当前可达性的证明。数据的上游、许可证和修改说明登记在 [rules.txt](../packaging/licenses/rules.txt)，随包分发，更换来源或转换方法时须同步修改。

- 域名取同一版本的 `direct-list.txt` 和 `proxy-list.txt`，分别对应 `cn`、`foreign`。普通条目按标签后缀匹配，`full:` 精确匹配；不执行上游正则表达式。两组可能有重叠，智能默认规则优先采用大陆分类。
- `geoip.dat` 按 [GeoIPList、GeoIP、CIDR 的公开定义](https://github.com/v2fly/v2ray-core/blob/master/app/router/routercommon/common.proto)读取。仅使用两字母国家或地区组，非 CN 组归并后扣除 CN 覆盖的范围；不把 ASN、服务商或 PRIVATE 条目当成境外地址。
- 通过 [GitHub 的发行件接口](https://docs.github.com/en/rest/releases/assets#get-a-release-asset)获取同一版的三个文件，逐一核对大小及 SHA-256。校验全部分组后，在状态目录中原子替换 `rules.json`，不改动应用包。下载取消、传输中断、校验或写入失败不替换上次有效文件。`rules.json` 损坏时预检会报错，不静默改用内置快照，重新更新即可修复。运行客户端重新载入后清理旧 DNS 与学习结果；如果存储版本与运行版本不同，请核对后台状态再重载或重启。

开发时用构建好的内核执行 `wataru-core rules 输出文件` 可生成最新版。在隔离环境中复现某一版本，可将对应 [Release 元数据](https://docs.github.com/en/rest/releases/releases#get-a-release-by-tag-name)保存为 `release.json`，连同三个同版发行件放在一个目录，再运行 `wataru-core rules 输出文件 发行数据目录`。仓库里的快照编入内核，更新后须重新构建才生效。生成文件的 `wataru.geo/1` 格式按 `geosite`、`geoip` 和地域分块；每组拼接 Base64 后以 gzip 解压，首行是版本与组名，后续为域名或十六进制左闭右开地址区间，IPv6 键加 2 的 128 次方。分组按需建索引，不要手工修改压缩数据。

### 开发验证

在[一次性测试容器](../CONTRIBUTING.md#验证命令)中执行 `bin/test-policy`，可检查离线分类、冲突、更新失败保留旧库，以及 TUN 投影是否与双栈地址规则一致。分块重取、取消和总期限在这里用替身下载检查。

[下载](../hosts/fetch/src/lib.rs)由内核直接发起，只信任内置的公共根证书。`bin/test-core -p wataru-fetch` 用回环 HTTPS 服务检查 TLS 信任、重定向、分段请求和传输中断。
