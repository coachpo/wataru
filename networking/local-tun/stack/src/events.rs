//! One session, one GUI pipe. Never route activity through a logger. A stalled
//! reader may lose telemetry but cannot block packet forwarding or teardown.
use rustix::fs::{FileType, OFlags, fcntl_getfl, fcntl_setfl, fstat};
use serde_json::{Value, json};
use std::io;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Duration, sleep};

#[derive(Clone)]
pub struct Events {
    pub activity: bool,
    queue: mpsc::Sender<Value>,
}

impl Events {
    pub fn start(activity: bool) -> io::Result<(Self, JoinHandle<()>)> {
        let out = io::stdout();
        let kind = FileType::from_raw_mode(fstat(&out)?.st_mode);
        let activity = activity && matches!(kind, FileType::Fifo | FileType::Socket);
        fcntl_setfl(&out, fcntl_getfl(&out)? | OFlags::NONBLOCK)?;
        let (queue, mut rx) = mpsc::channel::<Value>(2048);
        let writer = tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                let line = format!("{event}\n");
                let mut bytes = line.as_bytes();
                while !bytes.is_empty() {
                    match rustix::io::write(&out, bytes) {
                        Ok(0) => return,
                        Ok(n) => bytes = &bytes[n..],
                        Err(rustix::io::Errno::INTR) => continue,
                        Err(rustix::io::Errno::AGAIN) => sleep(Duration::from_millis(10)).await,
                        Err(_) => return,
                    }
                }
            }
        });
        Ok((Self { activity, queue }, writer))
    }

    pub fn send(&self, event: Value) {
        let _ = self.queue.try_send(event);
    }

    pub fn report(&self, data: &Value, id: u64) {
        if let Some(event) = filtered(data, id, self.activity) {
            self.send(event);
        }
    }

    #[cfg(test)]
    pub fn test_channel() -> (Self, mpsc::Receiver<Value>) {
        let (queue, rx) = mpsc::channel(16);
        (
            Self {
                activity: true,
                queue,
            },
            rx,
        )
    }
}

fn label<'a>(value: &'a Value, limit: usize, separators: &[u8]) -> Option<&'a str> {
    value.as_str().filter(|s| {
        !s.is_empty()
            && s.len() <= limit
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || separators.contains(&c))
    })
}

fn cache_page(data: &Value) -> Option<Value> {
    let serial = data["serial"].as_u64()?;
    let cleared = data["cleared"].as_bool()?;
    let total = data["total"].as_u64()?;
    let offset = data["offset"].as_u64()?;
    let page = data["entries"].as_array()?;
    if !(1..=i32::MAX as u64).contains(&serial)
        || total > 131064
        || offset > 131064
        || (cleared && (total != 0 || offset != 0))
        || page.len() as u64 > total.saturating_sub(offset).min(32)
    {
        return None;
    }
    let mut entries = Vec::with_capacity(page.len());
    for row in page {
        let host = label(&row["host"], 253, b"_.:-")?;
        let ip = row["ip"].as_str()?.parse::<std::net::IpAddr>().ok()?;
        let ttl = row["ttl"].as_u64().filter(|ttl| *ttl <= 3600)?;
        entries.push(json!({"host":host,"ip":ip,"ttl":ttl}));
    }
    Some(
        json!({"event":"dnsCache","id":0,"serial":serial,"cleared":cleared,
        "total":total,"offset":offset,"entries":entries}),
    )
}

// Do not blindly forward child JSON. Origin is an opt-in projection of the
// resolved target and application identity, not request text or a command line.
fn filtered(data: &Value, id: u64, activity: bool) -> Option<Value> {
    let mut event = match data["event"].as_str()? {
        "dnsCache" if id == 0 && activity => return cache_page(data),
        "origin" if activity => {
            let host = label(&data["host"], 253, b"_.:-")?;
            let mut item = json!({"event":"origin","id":id,"host":host});
            for key in ["process", "appName"] {
                if let Some(name) = data[key].as_str()
                    && !name.trim().is_empty()
                    && name.len() <= 255
                    && !name.contains(" --")
                    && name
                        .chars()
                        .all(|c| c.is_alphanumeric() || " ._()+-".contains(c))
                {
                    item[key] = name.into();
                }
            }
            for key in ["bundle", "signingID", "parentBundle"] {
                if let Some(bundle) = label(&data[key], 255, b"_.-") {
                    item[key] = bundle.into();
                }
            }
            if let Some(path) = data["processPath"].as_str()
                && path.starts_with('/')
                && path.len() <= 1024
                && !path.chars().any(char::is_control)
                && !path.contains(" --")
            {
                item["processPath"] = path.into();
            }
            if let Some(pid) = data["pid"]
                .as_u64()
                .filter(|v| (1..=i32::MAX as u64).contains(v))
            {
                item["pid"] = pid.into();
            }
            for key in ["port", "sourcePort"] {
                if let Some(port) = data[key]
                    .as_u64()
                    .filter(|v| (1..=u16::MAX as u64).contains(v))
                {
                    item[key] = port.into();
                }
            }
            for key in ["ip", "sourceIP", "resolvedIP"] {
                if let Some(ip) = data[key]
                    .as_str()
                    .and_then(|s| s.parse::<std::net::IpAddr>().ok())
                {
                    item[key] = ip.to_string().into();
                }
            }
            if let Some(status @ ("socket" | "unknown" | "forwarder")) =
                data["originStatus"].as_str()
            {
                item["originStatus"] = status.into();
            }
            if let Some(method @ ("ip" | "proxy" | "local" | "custom" | "none")) =
                data["dnsMethod"].as_str()
            {
                item["dnsMethod"] = method.into();
            }
            if let Some(group) = label(&data["groupID"], 134, b":_-")
                && group
                    .strip_prefix("group:")
                    .is_some_and(|s| !s.is_empty() && !s.contains(':'))
            {
                item["groupID"] = group.into();
            }
            return Some(item);
        }
        "profile" if data["ok"].is_boolean() => {
            return Some(json!({"event":"profile","id":id,"ok":data["ok"]}));
        }
        "decision" if matches!(data["action"].as_str(), Some("proxy" | "direct" | "reject")) => {
            json!({"event":"decision","id":id,"action":data["action"]})
        }
        "result" if data["success"].is_boolean() && data["latencyMs"].is_number() => {
            json!({"event":"result","id":id,"success":data["success"],"latencyMs":data["latencyMs"]})
        }
        _ => return None,
    };
    for key in ["entryID", "ruleID", "sourceID", "reason"] {
        if let Some(value) = label(&data[key], 128, b"_.:-") {
            event[key] = value.into();
        }
    }
    Some(event)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dns_pages_are_private_and_bounded() {
        let mut page = json!({"event":"dnsCache","id":0,"serial":1,"cleared":false,
            "total":1,"offset":0,"entries":[{"host":"app.test","ip":"198.18.0.4","ttl":27}]});
        assert_eq!(filtered(&page, 0, false), None);
        assert_eq!(filtered(&page, 0, true), Some(page.clone()));
        page["entries"][0]["extra"] = "unused".into();
        assert!(
            filtered(&page, 0, true).unwrap()["entries"][0]
                .get("extra")
                .is_none()
        );
        page["entries"][0]["ip"] = "not-an-address".into();
        assert_eq!(filtered(&page, 0, true), None);
        page["entries"] = json!([]);
        page["offset"] = 20.into();
        assert!(filtered(&page, 0, true).is_some());
        page["cleared"] = true.into();
        assert_eq!(filtered(&page, 0, true), None);
    }

    #[test]
    fn process_and_dns_fields_are_bounded_and_typed() {
        let mut item = json!({"event":"origin", "id":1, "host":"app.test", "ip":"198.18.1.1",
            "port":443, "sourceIP":"192.0.2.2", "sourcePort":45678, "pid":321,
            "processPath":"/Applications/Browser.app/Contents/MacOS/Browser",
            "signingID":"test.browser", "parentBundle":"test.parent", "appName":"Browser",
            "originStatus":"socket", "dnsMethod":"custom", "resolvedIP":"192.0.2.1"});
        assert_eq!(filtered(&item, 1, true), Some(item.clone()));
        item["pid"] = (-1).into();
        item["sourcePort"] = 65536.into();
        item["processPath"] = "/Applications/Browser --cookie=abc".into();
        item["resolvedIP"] = "user@host".into();
        let result = filtered(&item, 1, true).unwrap();
        for key in ["pid", "sourcePort", "processPath", "resolvedIP"] {
            assert!(result.get(key).is_none());
        }
    }

    #[test]
    fn only_a_private_origin_projection_is_allowed() {
        let mut origin = json!({"event":"origin","host":"app.test","process":"Browser Helper",
            "bundle":"test.local","groupID":"group:pair","command":"--private","cookie":"x"});
        assert_eq!(filtered(&origin, 4, false), None);
        assert_eq!(
            filtered(&origin, 4, true),
            Some(json!({"event":"origin","id":4,
            "host":"app.test","process":"Browser Helper","bundle":"test.local","groupID":"group:pair"}))
        );
        origin["process"] = "/tmp/app --secret".into();
        origin["bundle"] = "x".repeat(256).into();
        origin["groupID"] = "not-a-group".into();
        assert_eq!(
            filtered(&origin, 4, true),
            Some(json!({"event":"origin","id":4,"host":"app.test"}))
        );
        origin["host"] = "app.test/path?x".into();
        assert_eq!(filtered(&origin, 4, true), None);
        assert_eq!(
            filtered(
                &json!({"event":"profile","ok":true,"rules":["private"]}),
                5,
                false
            ),
            Some(json!({"event":"profile","id":5,"ok":true}))
        );
    }
}
