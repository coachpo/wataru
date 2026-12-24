'use strict';

const fs = require('node:fs');
const path = require('node:path');

const WINDOW = 1024;
const FILE = 'client.events.ndjson';

/** 桌面事件与原始日志分开。仅拿到状态目录所有权的监管者能写，停机也可读取。 */
class Journal {
  constructor(stateDir) {
    this.file = path.join(stateDir, FILE);
    this.previous = this.file + '.1';
    this.entries = [];
    this.pending = 0;
    this.rows = 0;
    this.timer = null;
    this.error = undefined;
    this.load(this.previous);
    this.load(this.file);
    this.entries = this.entries.slice(-WINDOW);
    // 新监管者的实时窗口可能在首次刷盘前已完全换代。保留加载时的磁盘边界，
    // 无需依赖墙钟，也无需记住窗口淘汰过的每个监管者。
    this.previousSupervisorID = this.entries.at(-1)?.supervisorID;
  }

  load(file) {
    try {
      const contents = fs.readFileSync(file, 'utf8');
      const lines = contents.split('\n');
      if (file === this.file) {
        this.rows = lines.length - 1;
        this.partial = !!lines.at(-1);
      }
      for (const line of lines) {
        if (!line) continue;
        try {
          this.entries.push(JSON.parse(line));
        } catch {
          // 进程被中止时可能只写入了一部分，不让截断行挡住下一轮监管的事件。
          this.error = '无法读取部分事件记录';
        }
      }
    } catch (err) {
      if (err.code !== 'ENOENT') this.error = '无法读取部分事件记录';
    }
  }

  append(event) {
    if (this.entries.length === WINDOW) this.entries.shift();
    this.entries.push(event);
    this.pending++;
    // 批量持久化且不在业务进程里写盘；即使输出落后也只保留同一个有界窗口。
    if (!this.timer) this.timer = setTimeout(() => this.flush(), 250).unref();
  }

  flush() {
    clearTimeout(this.timer);
    this.timer = null;
    if (!this.pending) return;
    const batch = this.entries.slice(-this.pending);
    try {
      if (this.rows >= WINDOW) {
        fs.renameSync(this.file, this.previous);
        this.rows = 0;
        this.partial = false;
      }
      const lines = batch.map((row) => JSON.stringify(row) + '\n').join('');
      fs.appendFileSync(this.file, this.partial ? '\n' + lines : lines, { mode: 0o600 });
      this.partial = false;
      this.rows += batch.length;
      this.pending = 0;
    } catch {
      this.error = '无法保存事件记录';
    }
  }

  read(cursor) {
    const index = cursor ? this.entries.findLastIndex(
      (row) => row.supervisorID === cursor.previousSupervisorID ||
        (row.supervisorID === cursor.supervisorID && row.seq <= cursor.seq),
    ) : -1;
    const exact = index >= 0 && this.entries[index].supervisorID === cursor.supervisorID &&
      this.entries[index].seq === cursor.seq;
    const events = this.entries.slice(index + 1);
    const first = events[0];
    const last = events.at(-1);
    const missing = cursor && !exact && first?.supervisorID === cursor.supervisorID
      ? first.seq - cursor.seq - 1 : undefined;
    const next = last ? { supervisorID: last.supervisorID, seq: last.seq } : cursor;
    if (last && this.previousSupervisorID && last.supervisorID !== this.previousSupervisorID) {
      next.previousSupervisorID = this.previousSupervisorID;
    }
    return {
      events,
      cursor: next,
      gap: !!cursor && !exact && missing !== 0,
      gapCount: missing > 0 ? missing : undefined,
      journalError: this.error,
    };
  }
}

module.exports = { Journal };
