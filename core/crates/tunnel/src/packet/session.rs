//! 本机报文流与出口数据报会话之间的转发。

use super::{Framer, Request, payload_length};
use crate::{link::Tunnel, meter::Meter};
use std::{pin::pin, time::Duration};
use wataru_base::{
    Fault, Result,
    clock::{sleep, within},
};

/// 设备侧收到 END 后，剩余输入、设备排空、发送 END 和等待 TLS 关闭共用一个期限。
/// `forward` 在设备正常排空后返回，不负责结束隧道。
pub async fn relay_device(tunnel: &Tunnel, stall: Duration, forward: impl Future<Output = Result<()>>) -> Result<()> {
    let deadline = async {
        tunnel.ended().await;
        sleep(stall).await;
    };
    let session = async {
        forward.await?;
        tunnel.finish();
        tunnel.closed().await
    };
    let outcome = tokio::select! {
        biased;
        fault = tunnel.failed() => Err(fault),
        result = session => result,
        () = deadline => Err(Fault::timed_out("等待数据报会话结束超时")),
    };
    if let Err(fault) = outcome {
        tunnel.destroy(fault);
    }
    tunnel.closed().await
}

/// 双向逐包校验并转发，任一方结束即结束整个会话。`meter` 只统计完整报文的载荷。
///
/// `request` 与 `mtu` 是出口已同意的用途和上限。写不动和收尾都有期限：对端仍有心跳
/// 不代表报文还在前进。
pub async fn relay(
    far: Tunnel,
    near: Tunnel,
    request: &Request,
    mtu: u16,
    stall: Duration,
    meter: &Meter,
) -> Result<()> {
    let framer = || if matches!(request, Request::Ip { .. }) { Framer::ip(mtu) } else { Framer::udp() };
    far.monitor();
    let outcome = {
        let mut down = pin!(copy(&far, &near, framer(), stall, |size| meter.add_down(size)));
        tokio::select! {
            biased;
            result = &mut down => result,
            result = copy(&near, &far, framer(), stall, |size| meter.add_up(size)) => match result {
                Ok(()) => {
                    far.finish();
                    meter.end_write();
                    let ending = within(stall, down).await;
                    ending.unwrap_or_else(|| Err(Fault::timed_out("等待数据报会话结束超时")))
                }
                failed => failed,
            },
        }
    };
    let outcome = match outcome {
        Ok(()) => {
            // 出口结束后不再有回包，本机一侧还没结束也不必再等。
            far.finish();
            meter.end_write();
            meter.end_read();
            let (closed, ()) = tokio::join!(far.closed(), near.settle(stall));
            closed
        }
        Err(fault) => {
            far.destroy(fault.clone());
            near.destroy(fault.clone());
            let _ = far.closed().await;
            Err(fault)
        }
    };
    meter.close();
    outcome
}

async fn copy(
    source: &Tunnel,
    sink: &Tunnel,
    mut framer: Framer,
    stall: Duration,
    count: impl Fn(usize),
) -> Result<()> {
    loop {
        let chunk = tokio::select! {
            biased;
            chunk = source.take(usize::MAX) => chunk?,
            // 失效的一端可能刚发来最后的报文，由另一个方向送出后再报告失败。
            fault = sink.failed() => {
                tokio::select! {
                    () = sink.exhausted() => {}
                    _ = source.failed() => {}
                }
                return Err(fault);
            }
        };
        let Some(chunk) = chunk else { return framer.finish() };
        let batch = framer.accept(chunk)?;
        if batch.is_empty() {
            continue;
        }
        let size = payload_length(&batch);
        tokio::select! {
            biased;
            result = within(stall, sink.write(batch)) => {
                result.unwrap_or_else(|| Err(Fault::timed_out("数据报排空超时")))?;
            }
            fault = source.failed() => return Err(fault),
        }
        count(size);
    }
}
