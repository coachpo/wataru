//! 候选线路的先后次序。

use std::cmp::Ordering;

/// 认证耗时的移动平均与波动，单位毫秒。
///
/// 用本线路的实测波动衡量差异是否可信，不设适用于所有网络的固定门槛。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Latency {
    mean: f64,
    deviation: f64,
}

impl Latency {
    /// 计入一次新的测量。
    pub fn observe(previous: Option<Self>, sample: f64) -> Self {
        let Some(Self { mean, deviation }) = previous else { return Self { mean: sample, deviation: 0.0 } };
        let error = sample - mean;
        Self { mean: mean + error / 4.0, deviation: deviation + (error.abs() - deviation) / 4.0 }
    }

    /// 差距超过两者波动之和才算更快。
    fn is_faster_than(self, other: Self) -> bool {
        other.mean - self.mean > self.deviation + other.deviation
    }
}

/// 参与比较的一条线路。各项按优先级排列，`false` 在前。
#[derive(Clone, Copy, Debug)]
pub(crate) struct Candidate {
    pub line: usize,
    /// 已知出口不具备所需能力。
    pub incapable: bool,
    /// 最近一次建链或探测因线路故障失败。
    pub unreachable: bool,
    /// 不属于用户偏好的类型。
    pub disfavored: bool,
    pub latency: Option<Latency>,
    /// 不是最近成功的线路。
    pub inactive: bool,
    /// 不是配置所选的线路。
    pub unselected: bool,
}

impl Candidate {
    /// 必须排在 `other` 之前。
    fn precedes(&self, other: &Self) -> bool {
        let class = |item: &Self| (item.incapable, item.unreachable, item.disfavored);
        match class(self).cmp(&class(other)) {
            Ordering::Equal => self.latency.zip(other.latency).is_some_and(|(own, other)| own.is_faster_than(other)),
            order => order.is_lt(),
        }
    }
}

/// 先比较能力、可达性和用户偏好，再比较延迟；都分不出先后时，依次取最近成功的、所选的、配置在前的线路。
///
/// “更快”可以传递，“差不多快”不能：甲比丙快、乙与两者都差不多时，两两比较会成环，不能交给通用排序。
/// 这里每次取出一条没有任何剩余线路必须排在它之前的线路，有多条时按后三项选择。因此明显更快的线路
/// 总在较慢的之前，其余次序只由后三项决定，与比较的顺序无关。
pub(crate) fn sort(mut rest: Vec<Candidate>) -> Vec<usize> {
    let mut order = Vec::with_capacity(rest.len());
    while !rest.is_empty() {
        let free = (0..rest.len()).filter(|&index| !rest.iter().any(|other| other.precedes(&rest[index])));
        let next = free.min_by_key(|&index| (rest[index].inactive, rest[index].unselected));
        order.push(rest.remove(next.expect("必须在前的关系没有环")).line);
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(line: usize) -> Candidate {
        Candidate {
            line,
            incapable: false,
            unreachable: false,
            disfavored: false,
            latency: None,
            inactive: true,
            unselected: true,
        }
    }

    fn latency(mean: f64, deviation: f64) -> Option<Latency> {
        Some(Latency { mean, deviation })
    }

    #[test]
    fn averages_follow_new_samples_slowly() {
        let first = Latency::observe(None, 100.0);
        assert_eq!(first, Latency { mean: 100.0, deviation: 0.0 });
        assert_eq!(Latency::observe(Some(first), 300.0), Latency { mean: 150.0, deviation: 50.0 });
        assert_eq!(Latency::observe(Some(first), 20.0), Latency { mean: 80.0, deviation: 20.0 });
    }

    /// 每一项都压过它之后的所有项。
    #[test]
    fn earlier_criteria_outweigh_all_later_ones() {
        let slow = latency(900.0, 1.0);
        let fast = latency(10.0, 1.0);
        for (winner, loser) in [
            (
                Candidate { unreachable: true, disfavored: true, latency: slow, ..line(1) },
                Candidate { incapable: true, latency: fast, inactive: false, unselected: false, ..line(0) },
            ),
            (
                Candidate { disfavored: true, latency: slow, ..line(1) },
                Candidate { unreachable: true, latency: fast, inactive: false, unselected: false, ..line(0) },
            ),
            (
                Candidate { latency: slow, ..line(1) },
                Candidate { disfavored: true, latency: fast, inactive: false, unselected: false, ..line(0) },
            ),
            (
                Candidate { latency: fast, ..line(1) },
                Candidate { latency: slow, inactive: false, unselected: false, ..line(0) },
            ),
            (Candidate { inactive: false, ..line(1) }, Candidate { unselected: false, ..line(0) }),
            (Candidate { unselected: false, ..line(1) }, line(0)),
            (line(0), line(1)),
        ] {
            let expected = [winner.line, loser.line];
            assert_eq!(sort(vec![winner, loser]), expected);
            if expected != [0, 1] {
                assert_eq!(sort(vec![loser, winner]), expected);
            }
        }
    }

    #[test]
    fn a_gap_within_the_observed_jitter_keeps_the_current_line() {
        let current = Candidate { latency: latency(100.0, 30.0), inactive: false, ..line(1) };
        for (other, order) in [((50.0, 20.0), [1, 0]), ((49.0, 20.0), [0, 1])] {
            assert_eq!(sort(vec![Candidate { latency: latency(other.0, other.1), ..line(0) }, current]), order);
        }
        // 没有测量过的线路不参与延迟比较。
        assert_eq!(sort(vec![Candidate { latency: latency(1.0, 0.0), ..line(0) }, line(1)]), [0, 1]);
        assert_eq!(sort(vec![line(0), Candidate { latency: latency(1.0, 0.0), ..line(1) }]), [0, 1]);
    }

    /// 两两比较：0 比 2 快，2 是当前线路因而先于 1，1 是所选线路因而先于 0。
    #[test]
    fn cyclic_preferences_still_put_the_faster_line_first() {
        let lines = [
            Candidate { latency: latency(10.0, 1.0), ..line(0) },
            Candidate { latency: latency(50.0, 45.0), unselected: false, ..line(1) },
            Candidate { latency: latency(90.0, 1.0), inactive: false, ..line(2) },
        ];
        for order in [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]] {
            assert_eq!(sort(order.map(|index| lines[index]).to_vec()), [1, 0, 2]);
        }
    }

    /// 任意组合都给出一个排列，不违反必须在前的关系；两条线路时与逐项比较一致。
    #[test]
    fn every_combination_is_ordered_consistently() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut random = |limit: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % limit
        };
        for _ in 0..20_000 {
            let count = 2 + random(4) as usize;
            let (active, selected) = (random(count as u64 + 1) as usize, random(count as u64) as usize);
            let lines: Vec<_> = (0..count)
                .map(|index| Candidate {
                    line: index,
                    incapable: random(5) == 0,
                    unreachable: random(4) == 0,
                    disfavored: random(3) == 0,
                    latency: (random(4) > 0)
                        .then(|| Latency { mean: random(100) as f64 / 3.0, deviation: random(40) as f64 / 3.0 }),
                    inactive: index != active,
                    unselected: index != selected,
                })
                .collect();
            let order = sort(lines.clone());
            let mut sorted = order.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, (0..count).collect::<Vec<_>>());
            for (at, &earlier) in order.iter().enumerate() {
                for &later in &order[at + 1..] {
                    assert!(!lines[later].precedes(&lines[earlier]), "{lines:?} {order:?}");
                }
            }
            if let [a, b] = &lines[..] {
                assert_eq!(order[0], pairwise(a, b), "{lines:?}");
            }
        }
    }

    /// 两条线路的逐项比较，返回在前的一条。
    fn pairwise(a: &Candidate, b: &Candidate) -> usize {
        let first = |a_first: bool| if a_first { a.line } else { b.line };
        for (a, b) in [(a.incapable, b.incapable), (a.unreachable, b.unreachable), (a.disfavored, b.disfavored)] {
            if a != b {
                return first(b);
            }
        }
        if let (Some(x), Some(y)) = (a.latency, b.latency) {
            let gap = x.mean - y.mean;
            if gap.abs() > x.deviation + y.deviation {
                return first(gap < 0.0);
            }
        }
        if a.inactive != b.inactive {
            return first(b.inactive);
        }
        first(a.unselected <= b.unselected)
    }
}
