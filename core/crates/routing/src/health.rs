//! 线路的主动探测。
//!
//! 每次探测都完成一次真实的 TLS 与认证，得到耗时和出口能力，不访问任何目标。同一出口的探测依次进行，
//! 不与正在建链的业务争用出口名额。

use crate::{
    faults::{UNAVAILABLE, is_before_target},
    selection::{Selection, State},
};
use std::{convert::Infallible, mem, time::Duration};
use wataru_base::{
    Abort, Fault, Result,
    clock::{Tick, sleep},
    fault::{TIMED_OUT, Text},
};
use wataru_config::{Wanted, category};
use wataru_tunnel::{
    open::{open_packet, stage},
    packet::{Capabilities, Request},
};

const MIN_PERIOD: Duration = Duration::from_secs(1);

impl Selection {
    /// 出口上正在进行的探测。
    pub fn probing(&self, state: &State, endpoint: usize) -> Option<Abort> {
        let mut lines = self.lines.iter().zip(&state.lines).filter(|(line, _)| line.endpoint == endpoint);
        lines.find_map(|(_, state)| state.probe.clone())
    }

    /// 等到默认出口有一条线路通过认证。没有一条还值得等待时，返回所选线路失败的原因。
    pub async fn verified(&self, signal: &Abort) -> Result<()> {
        let lines = self.plan.eligible(Wanted::default(), category(&self.network()))?;
        signal.attempt(self.until(|state| self.conclusion(state, &lines))).await
    }

    fn conclusion(&self, state: &State, lines: &[usize]) -> Option<Result<()>> {
        let mut reason = None;
        for &line in lines {
            let current = &state.lines[line];
            let online = current.is_online();
            match (&current.health, &current.fault) {
                (Some(_), None) if online => return Some(Ok(())),
                (_, Some(fault)) if online => {
                    reason.get_or_insert_with(|| fault.clone().with_route(&self.lines[line].id));
                }
                // 还没有轮到探测，或者组件仍在连接。
                _ if online || current.may_recover() => return None,
                _ => {
                    let code = current.status.as_ref().and_then(|status| status.code.clone());
                    let code = code.map_or(Text::from(UNAVAILABLE), Text::from);
                    let fault = Fault::new(code, "线路没有就绪").at("TRANSPORT").with_route(&self.lines[line].id);
                    reason.get_or_insert(fault);
                }
            }
        }
        Some(Err(reason.unwrap_or_else(|| Fault::new(UNAVAILABLE, "没有可用线路"))))
    }

    /// 定期安排全部线路。正在探测的线路等到下一个周期。
    pub async fn schedule(&self) -> Infallible {
        let period = self.connect.min(self.heartbeat).max(MIN_PERIOD);
        loop {
            sleep(period).await;
            for line in &mut self.lock().lines {
                line.due |= line.probe.is_none();
            }
            self.wake();
        }
    }

    /// 探测一个出口的线路，每轮依次各一次。反复变化的线路要等其余的都轮到之后才再次探测。
    pub async fn patrol(&self, endpoint: usize) -> Infallible {
        let lines: Vec<_> = (0..self.lines.len()).filter(|&line| self.lines[line].endpoint == endpoint).collect();
        loop {
            self.until(|state| lines.iter().any(|&line| state.lines[line].due).then_some(())).await;
            for &line in &lines {
                if let Some(signal) = self.start_probe(line) {
                    self.probe(line, &signal).await;
                }
            }
        }
    }

    /// 轮到一条线路。需要探测时登记，返回它的取消信号；此刻不能探测就跳过，等下次安排。
    fn start_probe(&self, line: usize) -> Option<Abort> {
        let mut state = self.lock();
        let allowed = state.opening[self.lines[line].endpoint] == 0 && self.allows(&state, line);
        let current = &mut state.lines[line];
        let due = mem::take(&mut current.due);
        let wanted = due && allowed && current.is_online();
        wanted.then(|| current.probe.insert(Abort::new()).clone())
    }

    async fn probe(&self, line: usize, signal: &Abort) {
        let started = Tick::now();
        let result = self.verify(line, signal).await;
        let elapsed = started.elapsed();
        let mut verified = None;
        {
            let mut state = self.lock();
            let current = &mut state.lines[line];
            current.probe = None;
            match result {
                // 被业务抢占不是线路故障；线路变化之前的结果也不再适用。
                _ if signal.is_aborted() => {}
                Ok((port, capabilities)) => {
                    current.verified(elapsed, capabilities);
                    verified = Some(port);
                }
                // 探测的 OPEN 不携带目标。能力应答和关闭期间的错误与整次探测超时一样归到建链，
                // 仍按原错误码区分线路中断和协议错误。
                Err(fault) if fault.is(TIMED_OUT) || !is_before_target(&fault) => {
                    current.failed(elapsed, &fault.with_stage(stage::CONNECT));
                }
                Err(fault) => current.failed(elapsed, &fault),
            }
        }
        if let Some(port) = verified {
            self.confirm(line, port);
        }
        self.wake();
    }

    /// 返回拨号端口和出口能力。
    async fn verify(&self, line: usize, signal: &Abort) -> Result<(u16, Capabilities)> {
        let exit = self.exit(line)?;
        let (_, grant) = open_packet(&exit, &Request::Probe, signal, &|_| {}).await?;
        Ok((exit.server.port, grant.capabilities))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{selection, status};
    use serde_json::json;

    /// 出口 `exit` 有三条线路，`other` 有一条。
    fn lines(options: serde_json::Value) -> Selection {
        selection(json!([["a", "uu"], ["b", "tcp"], ["c", "tcp"], ["far", "tcp", "other"]]), options)
    }

    /// 此刻依次轮到每条线路，返回开始探测的。
    fn started(selection: &Selection) -> Vec<usize> {
        (0..selection.lines.len()).filter(|&line| selection.start_probe(line).is_some()).collect()
    }

    #[test]
    fn each_change_is_probed_once() {
        let selection = lines(json!({}));
        assert_eq!(started(&selection), [0, 1, 2, 3]);
        assert!(started(&selection).is_empty());
        selection.update(vec![status("b", "tcp", json!({"dialPort": 9})), status("c", "tcp", json!({"dialPort": 3}))]);
        assert_eq!(started(&selection), [1]);
        selection.change_network(None);
        assert_eq!(started(&selection), [0, 1, 2, 3]);
    }

    #[test]
    fn unsuitable_lines_wait_for_the_next_round() {
        let selection = lines(json!({}));
        selection.update(vec![status("a", "uu", json!({"session": "connecting"}))]);
        assert_eq!(started(&selection), [1, 2, 3]);
        selection.update(vec![status("a", "uu", json!({}))]);
        assert_eq!(started(&selection), [0]);

        // 锁定后只剩所选线路，以及规则点名的另一个出口。
        let locked = lines(json!({"routePolicy": "locked"}));
        let names: Vec<_> = started(&locked).into_iter().map(|line| locked.lines[line].id.as_str()).collect();
        assert_eq!(names, ["a", "far"]);
    }

    #[test]
    fn nothing_starts_while_business_is_opening() {
        let selection = lines(json!({}));
        selection.lock().opening[0] = 1;
        assert_eq!(started(&selection), [3]);
        selection.lock().opening[0] = 0;
        assert!(started(&selection).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn rounds_follow_the_shorter_limit_and_skip_running_probes() {
        for (heartbeat, period) in [(90, 15), (5, 5), (0, 1)] {
            let mut selection = lines(json!({}));
            selection.heartbeat = Duration::from_secs(heartbeat);
            let selection = selection;
            for line in &mut selection.lock().lines {
                line.due = false;
            }
            selection.lock().lines[0].probe = Some(Abort::new());
            let started = Tick::now();
            let due = selection.until(|state| {
                let due: Vec<_> = state.lines.iter().map(|line| line.due).collect();
                due.contains(&true).then_some(due)
            });
            let due = tokio::select! {
                due = due => due,
                never = selection.schedule() => match never {},
            };
            assert_eq!(started.elapsed(), Duration::from_secs(period));
            // 第一条仍在探测，等到再下一轮。
            assert_eq!(due, [false, true, true, true]);
        }
    }
}
