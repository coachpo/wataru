//! 查询一个子进程实际持有的 TCP 套接字。
//!
//! cloudflared 的启动提示早于 bind，而且只打印传入的端口 0；主动连接探测又会触发新的 WebSocket 和登录。
//! 因此只看这个进程自己持有的套接字，不能把同机其他程序的端口或连接算进来。

#[cfg(target_os = "macos")]
const LSOF: &str = "/usr/sbin/lsof";

/// 进程在 127.0.0.1 上的监听端口。还没有监听或查询失败时为 `None`。
pub(super) async fn listener(pid: u32) -> Option<u16> {
    #[cfg(target_os = "macos")]
    return lsof::listener(LSOF, pid).await;
    #[cfg(not(target_os = "macos"))]
    return procfs::listener(pid).ok().flatten();
}

/// 进程此刻已建立的 443 连接的对端地址，不含接入的本地客户端和监听。`None` 表示查询失败。
pub(super) async fn outside(pid: u32) -> Option<Vec<String>> {
    #[cfg(target_os = "macos")]
    return lsof::peers(LSOF, pid).await;
    #[cfg(not(target_os = "macos"))]
    return procfs::peers(pid, 443).ok();
}

#[cfg(not(target_os = "macos"))]
mod procfs {
    use std::{
        collections::HashSet,
        fs, io,
        net::{IpAddr, Ipv4Addr, Ipv6Addr},
    };
    use wataru_base::addr::ip_text;

    const ESTABLISHED: &str = "01";
    const LISTEN: &str = "0A";

    struct Socket {
        local: (IpAddr, u16),
        remote: (IpAddr, u16),
    }

    pub fn listener(pid: u32) -> io::Result<Option<u16>> {
        let sockets = sockets(pid, "tcp", LISTEN)?;
        Ok(sockets.iter().find(|socket| socket.local.0 == Ipv4Addr::LOCALHOST).map(|socket| socket.local.1))
    }

    pub fn peers(pid: u32, port: u16) -> io::Result<Vec<String>> {
        let mut peers = Vec::new();
        for family in ["tcp", "tcp6"] {
            for Socket { remote: (address, remote), .. } in sockets(pid, family, ESTABLISHED)? {
                let address = ip_text(address);
                if remote == port && !peers.contains(&address) {
                    peers.push(address);
                }
            }
        }
        Ok(peers)
    }

    /// `/proc/PID/net` 是整个网络命名空间的视图，必须与进程持有的套接字取交集。
    fn sockets(pid: u32, family: &str, state: &str) -> io::Result<Vec<Socket>> {
        let mut held = HashSet::new();
        for file in fs::read_dir(format!("/proc/{pid}/fd"))? {
            // 列举之后刚关闭的描述符已经不在使用。
            if let Ok(target) = fs::read_link(file?.path()) {
                held.insert(target.into_os_string().into_encoded_bytes());
            }
        }
        let table = match fs::read_to_string(format!("/proc/{pid}/net/{family}")) {
            // 没有启用 IPv6。
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            table => table?,
        };
        let parse = |row: &str| {
            let fields: Vec<&str> = row.split_whitespace().collect();
            let &[_, local, remote, current, _, _, _, _, _, inode, ..] = &fields[..] else { return None };
            if current != state || !held.contains(format!("socket:[{inode}]").as_bytes()) {
                return None;
            }
            Some(Socket { local: endpoint(local)?, remote: endpoint(remote)? })
        };
        Ok(table.lines().filter_map(parse).collect())
    }

    /// 内核把网络字节序的地址按 32 位字打印成本机整数，端口则是普通的十六进制。
    fn endpoint(text: &str) -> Option<(IpAddr, u16)> {
        let (address, port) = text.split_once(':')?;
        let mut bytes = Vec::with_capacity(16);
        for start in (0..address.len()).step_by(8) {
            let word = u32::from_str_radix(address.get(start..start + 8)?, 16).ok()?;
            bytes.extend(word.to_ne_bytes());
        }
        let address = match <[u8; 4]>::try_from(&bytes[..]) {
            Ok(bytes) => IpAddr::from(bytes),
            Err(_) => Ipv6Addr::from(<[u8; 16]>::try_from(bytes).ok()?).into(),
        };
        Some((address, u16::from_str_radix(port, 16).ok()?))
    }
}

/// 系统自带的 lsof。测试在其他平台上用脚本代替它。
#[cfg(any(target_os = "macos", test))]
mod lsof {
    use std::{process::Stdio, time::Duration};
    use tokio::process::Command;
    use wataru_base::{addr::is_ip, clock::within};

    const LIMIT: Duration = Duration::from_secs(1);

    pub async fn listener(program: &str, pid: u32) -> Option<u16> {
        let listing = list(program, pid, "LISTEN").await?;
        listing.lines().find_map(|line| line.strip_prefix("n127.0.0.1:")?.parse().ok())
    }

    pub async fn peers(program: &str, pid: u32) -> Option<Vec<String>> {
        // 没有结果时 lsof 以失败退出。同时查询监听，才能区分没有连接与查询失败。
        let listing = list(program, pid, "LISTEN,ESTABLISHED").await?;
        let mut peers = Vec::new();
        for address in listing.lines().filter_map(peer) {
            if !peers.contains(&address) {
                peers.push(address);
            }
        }
        Some(peers)
    }

    async fn list(program: &str, pid: u32, states: &str) -> Option<String> {
        let mut command = Command::new(program);
        command.args(["-nP", "-a", "-p", &pid.to_string(), "-iTCP", &format!("-sTCP:{states}"), "-Fn"]);
        command.stdin(Stdio::null()).kill_on_drop(true);
        let output = within(LIMIT, command.output()).await?.ok()?;
        output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// 形如 `n192.0.2.1:50000->198.51.100.1:443`，IPv6 带方括号，后面可能还有状态说明。
    fn peer(line: &str) -> Option<String> {
        let (_, remote) = line.strip_prefix('n')?.rsplit_once("->")?;
        let host = remote.split_whitespace().next()?.strip_suffix(":443")?;
        let host = host.strip_prefix('[').and_then(|host| host.strip_suffix(']')).unwrap_or(host);
        is_ip(host).then(|| host.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn counts_only_sockets_the_process_holds_itself() {
        use std::{
            net::{TcpListener, TcpStream},
            process::Stdio,
        };
        let pid = std::process::id();
        let mut other = Command::new("/bin/cat").stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
        // 其他接口上的监听不是 cloudflared 的本地端点。
        let _wide = TcpListener::bind("0.0.0.0:0").unwrap();
        assert_eq!(procfs::listener(pid).unwrap(), None);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(procfs::listener(pid).unwrap(), Some(port));
        assert_eq!(procfs::listener(other.id()).unwrap(), None);

        assert_eq!(procfs::peers(pid, port).unwrap(), [""; 0]);
        let clients =
            [TcpStream::connect(("127.0.0.1", port)).unwrap(), TcpStream::connect(("127.0.0.1", port)).unwrap()];
        let mut peers = vec!["127.0.0.1"];
        // 容器可能没有启用 IPv6。
        let listener6 = TcpListener::bind(("::1", port));
        let client6 = listener6.is_ok().then(|| TcpStream::connect(("::1", port)).unwrap());
        peers.extend(client6.as_ref().map(|_| "::1"));
        assert_eq!(procfs::peers(pid, port).unwrap(), peers);
        assert_eq!(procfs::peers(other.id(), port).unwrap(), [""; 0]);
        // 接入的本地客户端以随机端口为对端。
        let local = clients[0].local_addr().unwrap().port();
        let accepted = listener.accept().unwrap().0;
        assert_eq!(accepted.peer_addr().unwrap().port(), local);
        assert_eq!(procfs::peers(pid, local).unwrap(), ["127.0.0.1"]);

        other.kill().unwrap();
        other.wait().unwrap();
        assert!(procfs::peers(other.id(), port).is_err(), "查询失败不能当作没有连接");
    }

    /// 核对参数后输出固定内容的替身。
    fn stub(name: &str, arguments: &str, listing: &str, status: i32) -> String {
        let path = std::env::temp_dir().join(format!("wataru-lsof-{}-{name}", std::process::id()));
        let path = path.to_str().unwrap().to_owned();
        let body = format!("#!/bin/sh\n[ \"$*\" = '{arguments}' ] || exit 9\nprintf '{listing}'\nexit {status}\n");
        // 由子进程写入，避免本进程持有的可写描述符使执行报 ETXTBSY。
        let write = ["-c", "printf %s \"$1\" > \"$0\" && chmod 755 \"$0\"", &path, &body];
        assert!(Command::new("/bin/sh").args(write).status().unwrap().success());
        // macOS 首次执行一个新文件时要先检查它，耗时可能超过查询的期限。
        assert_eq!(Command::new(&path).status().unwrap().code(), Some(9));
        path
    }

    #[tokio::test]
    async fn reads_the_listing_of_lsof() {
        // 查询的期限只有一秒，机器繁忙时启动脚本可能更久。阻塞任务存活期间，暂停的时钟不会自动前进。
        let (_release, held) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || held.recv());
        tokio::time::pause();
        const LISTEN: &str = "-nP -a -p 42 -iTCP -sTCP:LISTEN -Fn";
        const BOTH: &str = "-nP -a -p 42 -iTCP -sTCP:LISTEN,ESTABLISHED -Fn";
        let listing = "p42\\nf7\\nn*:9000\\nf8\\nn127.0.0.1:57725\\nf9\\nn127.0.0.1:57726\\n";
        let program = stub("listen", LISTEN, listing, 0);
        assert_eq!(lsof::listener(&program, 42).await, Some(57_725));
        assert_eq!(lsof::listener(&program, 43).await, None);
        std::fs::remove_file(program).unwrap();

        let listing = "p42\\nf8\\nn127.0.0.1:57725\\nf9\\nn127.0.0.1:57725->127.0.0.1:50001\\n\
            f10\\nn192.0.2.2:50002->198.51.100.1:443\\nf11\\nn192.0.2.2:50003->198.51.100.1:443 (ESTABLISHED)\\n\
            f12\\nn[2001:db8::2]:50004->[2001:db8::1]:443\\nf13\\nn192.0.2.2:50005->198.51.100.2:8443\\n\
            f14\\nn192.0.2.2:443->198.51.100.3:50006\\n";
        let program = stub("established", BOTH, listing, 0);
        assert_eq!(lsof::peers(&program, 42).await.unwrap(), ["198.51.100.1", "2001:db8::1"]);
        std::fs::remove_file(program).unwrap();

        // 只有监听时是有效的空集，查询失败则不是。
        let program = stub("idle", BOTH, "p42\\nf8\\nn127.0.0.1:57725\\n", 0);
        assert_eq!(lsof::peers(&program, 42).await.unwrap(), [""; 0]);
        std::fs::remove_file(program).unwrap();
        let program = stub("failed", BOTH, "", 1);
        assert_eq!(lsof::peers(&program, 42).await, None);
        std::fs::remove_file(program).unwrap();
        assert_eq!(lsof::peers("/nonexistent/lsof", 42).await, None);
    }
}
