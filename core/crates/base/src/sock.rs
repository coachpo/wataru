//! TCP 套接字选项与关闭方式。

use crate::{
    clock::{Tick, sleep},
    fault::{Fault, Result},
};
use socket2::{SockRef, TcpKeepalive};
use std::{ffi::c_int, io, os::fd::AsRawFd, time::Duration};
use tokio::{
    io::{AsyncWriteExt, Interest},
    net::TcpStream,
};

/// 收尾期限：写完最后一段后，最多再等这么久就释放描述符。
pub const LINGER: Duration = Duration::from_secs(2);
/// 收尾时最多读空的字节数，避免对端持续发送拖住关闭。
const DRAIN_LIMIT: usize = 1024 * 1024;
/// 系统不通知发送缓冲何时排空，只能定时查看。
const DRAIN_CHECK: Duration = Duration::from_millis(5);

/// 接入和拨出的连接使用同一组选项。对端可能已经复位，此时系统会拒绝设置，由后续读写报告。
pub fn tune(stream: &TcpStream) {
    let socket = SockRef::from(stream);
    let _ = socket.set_tcp_nodelay(true);
    // 只能探测当前这一跳；跨转发器的存活检查在已认证的 TLS 中进行。
    let keepalive =
        TcpKeepalive::new().with_time(Duration::from_secs(30)).with_interval(Duration::from_secs(1)).with_retries(10);
    let _ = socket.set_tcp_keepalive(&keepalive);
    // macOS 默认把紧急数据移出字节流，隧道会因此静默丢失一个字节。
    #[cfg(target_os = "macos")]
    let _ = socket.set_out_of_band_inline(true);
}

/// 拨号成功后、交接前核实套接字没有待决错误。不读取早到数据，也不把 FIN 当作失败。
/// 系统错误只能取一次，失败时调用方必须放弃这条连接。
pub fn check_connected(stream: &TcpStream) -> Result<()> {
    match stream.take_error()? {
        Some(error) => Err(error.into()),
        None => Ok(()),
    }
}

/// 以 RST 关闭，让对端知道数据不完整。写侧已经请求关闭时只能普通关闭。
pub fn reset(stream: TcpStream, write_closed: bool) {
    if !write_closed {
        let _ = SockRef::from(&stream).set_linger(Some(Duration::ZERO));
    }
    drop(stream);
}

/// 等到对端复位或本地出错。只收到 FIN 不会返回。
///
/// 因背压停读时，读取路径看不到复位，需要与写入并行等待。这里不取走系统记录的错误，
/// 接收缓冲里剩余的数据和连接的结局仍由读取如实报告。
pub async fn broken(stream: &TcpStream) {
    while stream.ready(Interest::ERROR).await.is_ok_and(|ready| !ready.is_error()) {}
}

/// 连接失效的原因。系统只记录一次，取走之后读取会把复位当成正常结束，因此只在放弃这条连接时调用。
pub fn failure(stream: &TcpStream) -> Fault {
    match stream.take_error() {
        Ok(Some(error)) | Err(error) => error.into(),
        // 已被另一处读写取走，连接同样不可用。
        Ok(None) => io::Error::from_raw_os_error(libc::ECONNRESET).into(),
    }
}

/// 等到对端复位或本地出错，返回原因。此后不能再使用这条连接。
pub async fn failed(stream: &TcpStream) -> Fault {
    broken(stream).await;
    failure(stream)
}

/// 等到已经写出的数据全部送达。对端离开，或者持续 `limit` 没有接收任何数据时也会返回。
///
/// 写入成功只表示系统收下了数据，以 RST 关闭会丢弃其中还没送达的部分。
pub async fn drained(stream: &TcpStream, limit: Duration) {
    let draining = async {
        let (mut left, mut moved) = (undelivered(stream), Tick::now());
        while left > 0 && moved.elapsed() < limit {
            sleep(DRAIN_CHECK).await;
            let now = undelivered(stream);
            if now < left {
                (left, moved) = (now, Tick::now());
            }
        }
    };
    tokio::select! {
        biased;
        () = broken(stream) => {}
        () = draining => {}
    }
}

/// 发送缓冲中还没得到对端确认的字节数。连接已经失效时没有可以等待的数据。
fn undelivered(stream: &TcpStream) -> c_int {
    let mut count: c_int = 0;
    #[cfg(target_os = "macos")]
    // SAFETY: 描述符在借用期间有效，长度与指向的整数一致。
    let status = unsafe {
        let mut length = size_of::<c_int>() as libc::socklen_t;
        let value = (&raw mut count).cast();
        libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_NWRITE, value, &mut length)
    };
    #[cfg(not(target_os = "macos"))]
    // SAFETY: 描述符在借用期间有效，这个请求只向指针写入一个整数。
    let status = unsafe { libc::ioctl(stream.as_raw_fd(), libc::TIOCOUTQ, &raw mut count) };
    if status == 0 { count } else { 0 }
}

/// 发送最后一段数据后尽快关闭。接收缓冲仍有数据时直接关闭会触发 RST，对端可能读不到这段应答。
pub async fn finish(mut stream: TcpStream, last: &[u8]) {
    let _ = crate::clock::within(LINGER, async {
        stream.write_all(last).await?;
        stream.shutdown().await?;
        let mut left = DRAIN_LIMIT;
        let mut buffer = [0; 4096];
        while left > 0 {
            match stream.try_read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => left = left.saturating_sub(count),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            }
        }
        Ok::<_, io::Error>(())
    })
    .await;
}

/// 把打开文件数的软上限提高到系统允许的最大值。每条连接至少占两个描述符，
/// macOS 图形程序的默认值只有 256。必须在启动子进程之前调用，由它们继承。
pub fn raise_file_limit() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let limit = getrlimit(Resource::Nofile);
    let Some(current) = limit.current else { return };
    // macOS 报告的硬上限可能高于内核实际接受的值，逐级回退。
    let ceiling = limit.maximum.unwrap_or(1 << 20).min(1 << 20);
    for target in [ceiling, 65_536, 10_240] {
        if target > current
            && target <= limit.maximum.unwrap_or(u64::MAX)
            && setrlimit(Resource::Nofile, Rlimit { current: Some(target), maximum: limit.maximum }).is_ok()
        {
            return;
        }
    }
}

pub fn peer_text(stream: &TcpStream) -> Result<String> {
    let peer = stream.peer_addr()?;
    Ok(format!("{}:{}", crate::listener::address_text(&peer), peer.port()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::AsyncReadExt, net::TcpListener};

    async fn connected() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, server) = tokio::join!(TcpStream::connect(listener.local_addr().unwrap()), listener.accept());
        (client.unwrap(), server.unwrap().0)
    }

    #[tokio::test]
    async fn a_reset_is_seen_without_reading_but_a_fin_is_not() {
        let (client, server) = connected().await;
        client.writable().await.unwrap();
        client.try_write(b"unread").unwrap();
        reset(client, false);
        assert_eq!(failed(&server).await.code(), "ECONNRESET");

        let (client, server) = connected().await;
        client.try_write(b"unread").ok();
        drop(client);
        assert!(crate::clock::within(Duration::from_millis(100), failed(&server)).await.is_none());
    }

    /// 写到两端的系统缓冲都装不下。对端的系统会随着数据到达陆续放宽窗口，一次写满不算。
    async fn fill(stream: &TcpStream) {
        while tokio::time::timeout(Duration::from_millis(100), stream.writable()).await.is_ok() {
            let _ = stream.try_write(&[1; 65_536]);
        }
    }

    #[tokio::test]
    async fn draining_ends_with_delivery_departure_or_silence() {
        let patient = Duration::from_secs(30);
        let (client, server) = connected().await;
        fill(&client).await;
        // 对端一直不读。
        let started = Tick::now();
        drained(&client, Duration::from_millis(50)).await;
        assert!(started.elapsed() >= Duration::from_millis(50) && undelivered(&client) > 0);
        // 对端开始读取，但中途有停顿。
        let reading = async {
            let mut buffer = vec![0; 65_536];
            loop {
                server.readable().await.unwrap();
                while server.try_read(&mut buffer).is_ok_and(|count| count > 0) {}
                sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::select! { () = drained(&client, patient) => {}, () = reading => {} }
        assert_eq!(undelivered(&client), 0);
        fill(&client).await;
        let leaving = async { reset(server, false) };
        tokio::join!(drained(&client, patient), leaving);
    }

    #[tokio::test]
    async fn the_last_reply_survives_unread_input() {
        let (mut client, server) = connected().await;
        client.write_all(&[1; 65_536]).await.unwrap();
        // 等数据全部到达。关闭之后才到的数据仍会引起复位，那不是这里要考察的。
        drained(&client, Duration::from_secs(30)).await;
        finish(server, b"refused").await;
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).await.unwrap();
        assert_eq!(reply, b"refused");
    }
}
