//! 桌面事件记录，与原始文本日志分开保存。
//!
//! 只有持有状态目录的监管者写入，停机后仍可读取。文件名、行格式和轮换方式在新旧版本之间共用。

use crate::{Role, messages::Report};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::VecDeque,
    fs::{self, OpenOptions},
    io::{self, ErrorKind, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    task::{Context, Poll},
    time::Duration,
};
use wataru_base::clock::Timer;

/// 内存里保留的条数，也是当前文件的轮换阈值。
const WINDOW: usize = 1024;
/// 批量落盘的延迟。突然被杀时最多丢失这段时间内的事件。
const FLUSH_DELAY: Duration = Duration::from_millis(250);

/// 调用方已经读到的位置。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    #[serde(rename = "supervisorID")]
    supervisor_id: String,
    seq: u64,
    /// 读取时磁盘上最后一条记录所属的更早的监管者。
    #[serde(rename = "previousSupervisorID", default, skip_serializing_if = "Option::is_none")]
    previous: Option<String>,
}

impl Cursor {
    /// 调用方没有给出，或给出的内容无法识别时，从窗口开头读起。
    pub fn parse(value: &Value) -> Option<Self> {
        Self::deserialize(value).ok()
    }
}

/// 游标之后的事件，各字段与快照平级。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page<'a> {
    events: Vec<&'a Report>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<Cursor>,
    /// 游标与首条事件之间有缺失，或无法确认是否缺失。
    gap: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    gap_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    journal_error: Option<&'static str>,
}

pub struct Journal {
    file: PathBuf,
    previous: PathBuf,
    entries: VecDeque<Report>,
    /// 窗口末尾尚未落盘的条数。
    pending: usize,
    due: Option<Timer>,
    /// 当前文件的行数。
    rows: usize,
    /// 当前文件以残缺的半行结尾。
    partial: bool,
    /// 装载时最后一条记录的监管者。新监管者的事件可能在首次落盘前就占满窗口，随后突然退出；
    /// 磁盘上只剩更早的记录时，游标凭它避免把旧事件当成新事件。
    earlier: Option<String>,
    error: Option<&'static str>,
}

fn supervisor(row: &Report) -> Option<&str> {
    row.get("supervisorID").and_then(Value::as_str)
}

fn seq(row: &Report) -> Option<u64> {
    row.get("seq").and_then(Value::as_u64)
}

impl Journal {
    pub fn open(state_dir: &Path, role: Role) -> Self {
        let name = role.name();
        let mut journal = Self {
            file: state_dir.join(format!("{name}.events.ndjson")),
            previous: state_dir.join(format!("{name}.events.ndjson.1")),
            entries: VecDeque::new(),
            pending: 0,
            due: None,
            rows: 0,
            partial: false,
            earlier: None,
            error: None,
        };
        journal.load(&journal.previous.clone());
        let current = journal.load(&journal.file.clone());
        journal.rows = current.matches('\n').count();
        journal.partial = !current.is_empty() && !current.ends_with('\n');
        journal.entries.drain(..journal.entries.len().saturating_sub(WINDOW));
        journal.earlier = journal.entries.back().and_then(supervisor).map(str::to_owned);
        journal
    }

    /// 装载一份文件并返回原文。进程被中止时可能只写下半行，坏行不能挡住其余记录。
    fn load(&mut self, file: &Path) -> String {
        const UNREADABLE: &str = "无法读取部分事件记录";
        let text = match fs::read(file) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) => {
                if error.kind() != ErrorKind::NotFound {
                    self.error = Some(UNREADABLE);
                }
                return String::new();
            }
        };
        for line in text.split('\n').filter(|line| !line.is_empty()) {
            match serde_json::from_str(line) {
                Ok(row) => self.entries.push_back(row),
                Err(_) => self.error = Some(UNREADABLE),
            }
        }
        text
    }

    pub fn append(&mut self, event: Report) {
        if self.entries.len() == WINDOW {
            self.entries.pop_front();
        }
        self.entries.push_back(event);
        self.pending += 1;
        self.due.get_or_insert_with(|| Timer::after(FLUSH_DELAY));
    }

    /// 是否到了该落盘的时候。没有待写事件时一直等待。
    pub fn poll_due(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.due.as_mut().map_or(Poll::Pending, |due| due.poll_expired(cx))
    }

    /// 写出全部待写事件。失败时保留，随下一批重试。
    pub fn flush(&mut self) {
        self.due = None;
        if self.pending == 0 {
            return;
        }
        match self.write() {
            Ok(()) => self.pending = 0,
            Err(_) => self.error = Some("无法保存事件记录"),
        }
    }

    fn write(&mut self) -> io::Result<()> {
        if self.rows >= WINDOW {
            fs::rename(&self.file, &self.previous)?;
            (self.rows, self.partial) = (0, false);
        }
        // 残缺的半行单独成行，不能吞掉接在后面的新事件。
        let mut lines = if self.partial { b"\n".to_vec() } else { Vec::new() };
        let batch = self.entries.range(self.entries.len().saturating_sub(self.pending)..);
        let count = batch.len();
        for row in batch {
            serde_json::to_writer(&mut lines, row)?;
            lines.push(b'\n');
        }
        let mut file = OpenOptions::new().append(true).create(true).mode(0o600).open(&self.file)?;
        let length = file.metadata()?.len();
        // 磁盘写满时可能只写入一部分。退回原长度，这一批才能原样重试。
        file.write_all(&lines).inspect_err(|_| drop(file.set_len(length)))?;
        self.partial = false;
        self.rows += count;
        Ok(())
    }

    pub fn read(&self, cursor: Option<&Cursor>) -> Page<'_> {
        let seen = cursor.and_then(|cursor| {
            self.entries.iter().rposition(|row| {
                let owner = supervisor(row);
                (owner.is_some() && owner == cursor.previous.as_deref())
                    || (owner == Some(cursor.supervisor_id.as_str()) && seq(row).is_some_and(|seq| seq <= cursor.seq))
            })
        });
        let exact = cursor.zip(seen).is_some_and(|(cursor, index)| {
            let row = &self.entries[index];
            supervisor(row) == Some(cursor.supervisor_id.as_str()) && seq(row) == Some(cursor.seq)
        });
        let events: Vec<_> = self.entries.range(seen.map_or(0, |index| index + 1)..).collect();
        // 只有首条事件与游标属于同一监管者时才能算出缺了几条。
        let missing = cursor.filter(|_| !exact).and_then(|cursor| {
            let first = events.first().filter(|row| supervisor(row) == Some(cursor.supervisor_id.as_str()))?;
            Some(seq(first)?.saturating_sub(cursor.seq + 1))
        });
        let next = match events.last().and_then(|row| Some((supervisor(row)?, seq(row)?))) {
            Some((supervisor, seq)) => Some(Cursor {
                supervisor_id: supervisor.to_owned(),
                seq,
                previous: self.earlier.clone().filter(|earlier| earlier != supervisor),
            }),
            None => cursor.cloned(),
        };
        Page {
            events,
            cursor: next,
            gap: cursor.is_some() && !exact && missing != Some(0),
            gap_count: missing.filter(|count| *count > 0),
            journal_error: self.error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Directory;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    fn row(supervisor: &str, seq: u64) -> Report {
        let Value::Object(row) = json!({"supervisorID": supervisor, "seq": seq}) else { unreachable!() };
        row
    }

    fn cursor(supervisor: &str, seq: u64, previous: Option<&str>) -> Cursor {
        Cursor { supervisor_id: supervisor.into(), seq, previous: previous.map(str::to_owned) }
    }

    fn fill(journal: &mut Journal, supervisor: &str, count: u64) {
        for seq in 1..=count {
            journal.append(row(supervisor, seq));
        }
    }

    #[tokio::test]
    async fn a_slow_reader_sees_a_bounded_window_and_the_size_of_the_gap() {
        let directory = Directory::new("journal-window");
        let mut journal = Journal::open(directory.path(), Role::Client);
        fill(&mut journal, "first", 1200);
        journal.flush();
        let page = journal.read(Some(&cursor("first", 100, None)));
        assert_eq!((page.events.len(), page.gap, page.gap_count), (1024, true, Some(76)));
        let position = page.cursor.clone().unwrap();
        journal.append(row("next", 1));
        journal.flush();
        let reopened = Journal::open(directory.path(), Role::Client);
        let page = reopened.read(Some(&position));
        assert!(!page.gap);
        assert_eq!(page.events, [&row("next", 1)]);
        assert_eq!(page.journal_error, None);
    }

    #[tokio::test]
    async fn a_torn_last_line_hides_neither_older_nor_newer_events() {
        let directory = Directory::new("journal-torn");
        let file = directory.path().join("client.events.ndjson");
        fs::write(&file, "{\"supervisorID\":\"old\",\"seq\":1}\n{\"supervisorID\":\"old").unwrap();
        let mut journal = Journal::open(directory.path(), Role::Client);
        journal.append(row("new", 1));
        journal.flush();
        let recovered = Journal::open(directory.path(), Role::Client);
        let page = recovered.read(None);
        assert_eq!(page.journal_error, Some("无法读取部分事件记录"));
        assert_eq!(page.events, [&row("old", 1), &row("new", 1)]);
    }

    #[tokio::test]
    async fn a_window_lost_before_its_first_flush_never_replays_older_events() {
        let directory = Directory::new("journal-lost-window");
        let mut disk = Journal::open(directory.path(), Role::Client);
        fill(&mut disk, "A", 1024);
        disk.flush();
        let mut live = Journal::open(directory.path(), Role::Client);
        fill(&mut live, "B", 1024);
        let page = live.read(None);
        assert_eq!(page.events.len(), 1024);
        assert!(page.events.iter().all(|row| supervisor(row) == Some("B")));
        let position = page.cursor.unwrap();
        assert_eq!(position, cursor("B", 1024, Some("A")));

        // B 在落盘前被中止，磁盘上全是更早的 A。
        let stopped = Journal::open(directory.path(), Role::Client);
        let page = stopped.read(Some(&position));
        assert!(page.events.is_empty() && page.gap);
        assert_eq!(page.cursor.as_ref(), Some(&position));

        let mut next = Journal::open(directory.path(), Role::Client);
        next.append(row("C", 1));
        let page = next.read(page.cursor.as_ref());
        assert_eq!(page.events, [&row("C", 1)]);
        assert_eq!(page.cursor, Some(cursor("C", 1, Some("A"))));
        assert!(next.read(page.cursor.as_ref()).events.is_empty());
    }

    #[tokio::test]
    async fn losing_only_the_last_batch_keeps_the_live_position() {
        let directory = Directory::new("journal-lost-batch");
        let mut live = Journal::open(directory.path(), Role::Client);
        live.append(row("same", 1));
        live.flush();
        live.append(row("same", 2));
        let position = live.read(None).cursor.unwrap();
        let stopped = Journal::open(directory.path(), Role::Client);
        let page = stopped.read(Some(&position));
        assert!(page.events.is_empty());
        assert_eq!(page.cursor.as_ref(), Some(&position));
        let mut next = Journal::open(directory.path(), Role::Client);
        next.append(row("next", 1));
        assert_eq!(next.read(Some(&position)).events, [&row("next", 1)]);
    }

    #[tokio::test]
    async fn files_rotate_before_a_batch_and_stay_private() {
        let directory = Directory::new("journal-rotate");
        let file = directory.path().join("client.events.ndjson");
        let previous = directory.path().join("client.events.ndjson.1");
        let lines = |file: &Path| fs::read_to_string(file).unwrap().lines().count();
        let mut journal = Journal::open(directory.path(), Role::Client);
        fill(&mut journal, "A", 1023);
        journal.flush();
        fill(&mut journal, "A", 10);
        journal.flush();
        assert_eq!(lines(&file), 1033);
        assert!(!previous.exists());
        journal.append(row("A", 11));
        journal.flush();
        assert_eq!((lines(&previous), lines(&file)), (1033, 1));
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(Journal::open(directory.path(), Role::Client).read(None).events.len(), 1024);
    }

    #[tokio::test(start_paused = true)]
    async fn events_are_written_in_one_delayed_batch_and_retried_after_a_failure() {
        let directory = Directory::new("journal-batch");
        let state = directory.path().join("missing");
        let mut journal = Journal::open(&state, Role::Client);
        let due = async |journal: &mut Journal| std::future::poll_fn(|cx| journal.poll_due(cx)).await;
        journal.append(row("A", 1));
        let started = tokio::time::Instant::now();
        due(&mut journal).await;
        assert_eq!(started.elapsed(), FLUSH_DELAY);
        journal.flush();
        assert_eq!(journal.read(None).journal_error, Some("无法保存事件记录"));

        fs::create_dir(&state).unwrap();
        journal.append(row("A", 2));
        due(&mut journal).await;
        journal.flush();
        assert_eq!(Journal::open(&state, Role::Client).read(None).events, [&row("A", 1), &row("A", 2)]);
    }
}
