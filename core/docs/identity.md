# 身份与凭据

[文档导航](../ARCHITECTURE.md) · [Cloudflare Tunnel](cloudflare.md) · [TCP 端口映射](port-mapping.md)

同一出口的各条线路共用一套端到端身份。下文用于手动管理内核，使用 `exit.tunnel.test` 作为证书的 DNS 身份。这个名称只需与证书的 SAN 匹配，使用本地转发端口时无需解析它。转发工具的公网主机名和本地拨号地址各自独立。

使用 [Linux 统一出口包](../../docs/linux.md#初始化与连接)时，`twinferry setup` 可以生成新身份或引用已有身份。直接按该命令输出的文件路径和 `serverName` 配置 Mac，不必执行下文的创建命令。CA 文件只用于验证出口，既不安装到系统信任库，也不用于解密目标网站。

| 文件 | 出口电脑 | 入口电脑 |
| --- | --- | --- |
| `identity/server-chain.pem` | 服务器证书，叶证书在前，按需附中间证书 | 无需分发 |
| `identity/server-key.pem` | 匹配的 PEM 私钥，只有服务端读取 | 禁止分发 |
| `identity/ca.pem` | 私有 CA 公钥证书，便于核对 | 私有 CA 部署用 `--ca-file` 指定 |
| `identity/client.token` | 用于校验 | 同一份文件，用于认证 |
| `issuer/` | 私有 CA 的签发材料，签发后移到受保护的离线位置 | 禁止分发 |

手动示例沿用底层脚本目录 `$HOME/.simple-tunnel`，不是应用包或 Linux 管理命令的默认配置路径。已有文件可直接引用绝对路径。真实材料保存在仓库外。测试目录里的私钥、证书与固定凭据都是公开的。

## 生成客户端凭据

仅在出口执行一次。命令使用独占创建，遇到同名文件会失败，请勿覆盖已有凭据。

```bash
(
  set -eu
  umask 077
  D="$HOME/.simple-tunnel/identity"
  mkdir -p "$D"
  node -e 'const fs = require("node:fs"), crypto = require("node:crypto");
    fs.writeFileSync(process.argv[1], crypto.randomBytes(32).toString("base64url") + "\n", {flag:"wx",mode:0o600})' "$D/client.token"
)
```

## 服务器证书

有可用证书时，把 PEM 证书链和匹配私钥放到表中位置，示例的 `--server-name` 换成实际的 DNS 或 IP SAN。服务端需要能直接读取私钥，CLI 不接收解锁口令。使用 Node.js 默认信任的 CA 时，客户端省略 `--ca-file`。

### 用私有 CA 签发

没有证书时，可在出口用 OpenSSL 3 执行以下命令。准备好 CA 私钥的加密口令，按提示输入和确认，签发时再次输入。应用运行无需安装 OpenSSL 命令行程序。

```bash
(
  set -eu
  umask 077
  D="$HOME/.simple-tunnel/identity"
  I="$HOME/.simple-tunnel/issuer"
  test -d "$D"
  test ! -e "$D/server-key.pem"
  test ! -e "$D/server-chain.pem"
  test ! -e "$D/ca.pem"
  mkdir "$I"
  openssl req -x509 -newkey rsa:3072 -sha256 -days 3650 \
    -subj '/CN=TwinFerry Private CA' \
    -addext 'basicConstraints=critical,CA:TRUE,pathlen:0' \
    -addext 'keyUsage=critical,keyCertSign,cRLSign' \
    -keyout "$I/ca-key.pem" -out "$I/ca.pem"
  openssl req -new -newkey rsa:3072 -noenc -subj '/CN=exit.tunnel.test' \
    -keyout "$D/server-key.pem" -out "$I/server.csr"
  printf '%s\n' 'basicConstraints=critical,CA:FALSE' 'keyUsage=critical,digitalSignature' \
    'extendedKeyUsage=serverAuth' 'subjectAltName=DNS:exit.tunnel.test' > "$I/server.ext"
  openssl x509 -req -sha256 -days 365 -in "$I/server.csr" -extfile "$I/server.ext" \
    -CA "$I/ca.pem" -CAkey "$I/ca-key.pem" -CAcreateserial -out "$D/server-chain.pem"
  cp "$I/ca.pem" "$D/ca.pem"
  openssl verify -purpose sslserver -verify_hostname exit.tunnel.test \
    -CAfile "$D/ca.pem" "$D/server-chain.pem"
)
```

根证书直接签发的例子只需在 `server-chain.pem` 中放叶证书。校验命令应输出 `OK`。命令参数见 OpenSSL 的 [req](https://docs.openssl.org/3.0/man1/openssl-req/)、[x509](https://docs.openssl.org/3.0/man1/openssl-x509/) 与 [verify](https://docs.openssl.org/3.0/man1/openssl-verify/)。

## 分发和检查

1. 在入口电脑执行 `(umask 077 && mkdir -p "$HOME/.simple-tunnel/identity")`。经可信的加密文件传输渠道，只复制 `client.token` 和私有 CA 的 `ca.pem` 到入口同名目录。通过独立可信渠道核对 CA 指纹。
2. 在持有相关文件的电脑限制访问权限，例如 `chmod 600 "$HOME/.simple-tunnel/identity/client.token"`。在出口同样保护服务器私钥。Cloudflare 和端口映射进程均无需这些文件。
3. 保证两端时钟准确。按下方说明检查各自持有的证书。

私有 CA 部署在两端分别运行第一条检查，核对输出的 SHA-256 指纹是否相同。

```bash
D="$HOME/.simple-tunnel/identity"
openssl x509 -in "$D/ca.pem" -noout -fingerprint -sha256
```

服务器证书只在出口电脑检查。确认有效期覆盖使用时间，SAN 包含入口配置的预期身份。

```bash
D="$HOME/.simple-tunnel/identity"
openssl x509 -in "$D/server-chain.pem" -noout -dates -ext subjectAltName
```

签发、续期和分发由证书管理者完成。角色在启动时读取文件，更换证书和密钥后须重启服务端。更换信任根时先让客户端信任所需的 CA 并重启客户端。更换共享凭据时两端必须使用相同值并重启。详见[运行手册](operations.md)和[安全边界](../../docs/security.md)。
