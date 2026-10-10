'use strict';

/**
 * 通用工具：日志、socket 读写与转发、按需读取、TCP 拨号、DNS 缓存。
 *
 * server.js 与 client.js 共用这里；本文件只放与协议、密码学无关的部分。
 */

const net = require('node:net');
const dns = require('node:dns');
const fs = require('node:fs');

// TCP keepalive 首探延迟：回收对端静默消失（休眠、断网、NAT 静默回收）后永久停在
// ESTABLISHED 的半开连接。合法空闲隧道有探测应答，不会被误杀。
// 注意 Node 底层按 ~~(ms/1000) 转成整秒，小于 1000ms 的值会退化为系统默认，所以传 30000。
const KEEPALIVE_INITIAL_DELAY_MS = 30_000;

// 握手阶段（读首个字节、协议解析、SOCKS5 协商、隧道握手）的空闲上限，进入隧道后取消。
const HANDSHAKE_TIMEOUT_MS = 30_000;

// 连接被上限拒绝（drop）与握手失败日志的聚合窗口。
const DROP_LOG_INTERVAL_MS = 10_000;

// DNS 缓存：正向 TTL 可配，负向短 TTL 用于挡住反复解析失败。
const DNS_NEGATIVE_TTL_MS = 5_000;
const DNS_CACHE_MAX_ENTRIES = 1024;

// ---------------------------------------------------------------------------
// 日志
// ---------------------------------------------------------------------------

let logSinkBroken = false;

// 日志被管道接走而读端先退出时会触发 EPIPE，未处理的 'error' 事件会直接杀掉进程：
// 对一个长期运行的服务来说，日志没了远比进程没了轻，所以这里只停写、不退出。
process.stdout.on('error', () => {
  logSinkBroken = true;
});
process.stderr.on('error', () => {});

function log(message) {
  if (logSinkBroken) return;
  process.stdout.write(`${new Date().toISOString()} ${message}\n`);
}

function fail(message) {
  process.stderr.write(`${new Date().toISOString()} 错误: ${message}\n`);
  process.exit(1);
}

/** 进程级兜底：记日志后用非 0 退出码结束，交由监督者（launchd/systemd/daemon.js）重启。 */
function installProcessGuards() {
  // 不建议在未捕获异常后继续服务：那时进程状态已不可信。
  process.on('uncaughtException', (err) => fail(`未捕获异常: ${err?.stack ?? err}`));
  process.on('unhandledRejection', (reason) => fail(`未处理的 Promise 拒绝: ${reason?.stack ?? reason}`));
}

/** 命令行/环境变量/文件三种来源的口令读取；不做日志，避免泄漏。 */
function loadSecret({ value, file, envValue, name }) {
  if (value !== undefined && value !== null) return String(value);
  if (file !== undefined && file !== null) {
    const text = fs.readFileSync(file, 'utf8');
    // 文件通常用 echo/编辑器写入，末尾换行不算口令的一部分。
    return text.replace(/\r?\n$/, '');
  }
  if (envValue !== undefined) return envValue;
  throw new Error(`必须设置${name}：--password、--password-file 或环境变量`);
}

// ---------------------------------------------------------------------------
// socket 读写
// ---------------------------------------------------------------------------

/** socket 是否还能接受写入（被销毁或我们自己 end 过就不能了）。 */
function isWritable(socket) {
  return !socket.destroyed && !socket.writableEnded;
}

/**
 * 尽力写入：对端可能已经断开，此时 Node 会 destroy 并异步 emit 'error'（见 net.js writeAfterFIN）
 * 或直接抛错。这里统一改成“不写、不报错”，返回是否真的写了。
 */
function writeTo(socket, payload) {
  if (!isWritable(socket)) return false;
  socket.write(payload);
  return true;
}

/** 发送最后一段数据后尽快关闭，避免半开连接占着文件描述符。 */
function endSoon(socket, payload) {
  if (!isWritable(socket)) {
    socket.destroy();
    return;
  }
  const timer = setTimeout(() => socket.destroy(), 2000);
  timer.unref();
  const done = () => {
    clearTimeout(timer);
    socket.destroy();
  };
  socket.once('close', () => clearTimeout(timer));
  if (payload) socket.end(payload, done);
  else socket.end(done);
}

/**
 * 双向转发，任意一侧结束时销毁另一侧。
 * 两个对象都开 allowHalfOpen：对端 FIN 只关它那一半，所以半关闭可以穿过隧道继续传数据。
 */
function relay(a, b) {
  a.pipe(b);
  b.pipe(a);
  a.on('error', () => {});
  b.on('error', () => {});
  a.on('close', () => b.destroy());
  b.on('close', () => a.destroy());
}

/**
 * 明确拒绝一个连接：用 RST 结束，而不是温柔的 FIN。
 * 用于“这不是本协议的客户端”这类情况：RST 让对端立刻知道连接被拒，
 * 也避免扫描器把半开连接留在 FIN_WAIT_2 里。
 */
function rejectSocket(socket) {
  if (socket.destroyed) return;
  if (typeof socket.resetAndDestroy === 'function') socket.resetAndDestroy();
  else socket.destroy();
}

/** 达到连接上限后被拒的连接按窗口聚合记一行，避免洪峰刷爆日志。 */
function attachDropLog(server) {
  let dropped = 0;
  let timer = null;
  server.on('drop', () => {
    dropped += 1;
    if (timer !== null) return;
    timer = setTimeout(() => {
      log(`连接数已达上限 ${server.maxConnections}，${dropped} 个新连接被拒绝`);
      dropped = 0;
      timer = null;
    }, DROP_LOG_INTERVAL_MS);
    timer.unref();
  });
}

/**
 * 按需读取的 socket 读取器：按固定字节数读取，握手阶段解析用。
 * 解析完成后调用 release() 摘掉监听器并交还剩余字节，之后 socket 可安全地进入 pipe 或加密隧道。
 */
class SocketReader {
  constructor(socket) {
    this.socket = socket;
    this.chunks = [];
    this.length = 0;
    this.error = null;
    this.ended = false;
    this.waiter = null;

    this.onData = (chunk) => {
      this.chunks.push(chunk);
      this.length += chunk.length;
      this.settle();
    };
    this.onError = (err) => {
      this.error = this.error || err;
      this.settle();
    };
    this.onEnd = () => {
      this.ended = true;
      this.settle();
    };

    socket.on('data', this.onData);
    socket.on('error', this.onError);
    socket.on('end', this.onEnd);
    socket.on('close', this.onEnd);
  }

  buffered() {
    return this.chunks.length === 1 ? this.chunks[0] : Buffer.concat(this.chunks, this.length);
  }

  take(n) {
    const all = this.buffered();
    const head = Buffer.from(all.subarray(0, n));
    const tail = all.subarray(n);
    this.chunks = tail.length > 0 ? [Buffer.from(tail)] : [];
    this.length = tail.length;
    return head;
  }

  /** 把已读出的字节放回缓冲头部，用于协议嗅探后回退。 */
  unshift(chunk) {
    this.chunks.unshift(chunk);
    this.length += chunk.length;
  }

  settle() {
    const waiter = this.waiter;
    if (!waiter) return;
    if (this.error) {
      this.waiter = null;
      waiter.reject(this.error);
      return;
    }
    let chunk = null;
    try {
      chunk = waiter.take();
    } catch (err) {
      this.waiter = null;
      waiter.reject(err);
      return;
    }
    if (chunk !== null) {
      this.waiter = null;
      waiter.resolve(chunk);
      return;
    }
    if (this.ended) {
      this.waiter = null;
      waiter.reject(new Error('连接在读取完成前关闭'));
    }
  }

  /** 等待 take() 取到数据；take() 返回 null 表示还需要更多字节。 */
  waitFor(take) {
    if (this.error) return Promise.reject(this.error);
    return new Promise((resolve, reject) => {
      this.waiter = { take, resolve, reject };
      this.settle();
    });
  }

  /** 读取固定字节数。 */
  read(n) {
    return this.waitFor(() => (this.length >= n ? this.take(n) : null));
  }

  /** 摘掉监听器并返回尚未消费的字节；之后这个 socket 可安全地交给别人（pipe / 加密隧道）。 */
  release() {
    this.socket.off('data', this.onData);
    this.socket.off('error', this.onError);
    this.socket.off('end', this.onEnd);
    this.socket.off('close', this.onEnd);
    const leftover = this.chunks;
    this.chunks = [];
    this.length = 0;
    return leftover;
  }
}

/** 把 16 字节 IPv6 地址格式化成文本（尽量使用 :: 压缩，同 RFC 5952）。 */
function ipv6ToString(buffer) {
  const groups = [];
  for (let i = 0; i < 16; i += 2) groups.push(buffer.readUInt16BE(i));

  let bestStart = -1;
  let bestLength = 0;
  let runStart = -1;
  let runLength = 0;
  for (let i = 0; i < groups.length; i++) {
    if (groups[i] === 0) {
      if (runLength === 0) runStart = i;
      runLength += 1;
      if (runLength > bestLength) {
        bestLength = runLength;
        bestStart = runStart;
      }
    } else {
      runLength = 0;
    }
  }

  if (bestLength < 2) return groups.map((group) => group.toString(16)).join(':');
  const left = groups.slice(0, bestStart).map((group) => group.toString(16)).join(':');
  const right = groups.slice(bestStart + bestLength).map((group) => group.toString(16)).join(':');
  return `${left}::${right}`;
}

/** 日志里的目标写法：IPv6 需要方括号，否则 host:port 会有歧义。 */
function formatTarget({ host, port }) {
  return net.isIPv6(host) ? `[${host}]:${port}` : `${host}:${port}`;
}

/**
 * 连接一个 TCP 目标，超时后销毁并抛出带 code='ETIMEDOUT' 的错误。
 * 失败的 errno 由调用方用 tunnel.js 的 mapConnectError 转成状态码。
 */
function dial({ host, port, timeoutMs, lookup }) {
  return new Promise((resolve, reject) => {
    let socket;
    try {
      socket = net.connect({
        host,
        port,
        keepAlive: true,
        keepAliveInitialDelay: KEEPALIVE_INITIAL_DELAY_MS,
        lookup,
        // 对端 FIN 只关闭它那一半：不自动 end 我们的写侧，否则后续写入会变成 EPIPE 销毁。
        allowHalfOpen: true,
      });
    } catch (err) {
      reject(err);
      return;
    }

    // 常驻 error 监听：socket 的异步错误（对端 RST、EPIPE 等）不能变成未捕获异常。
    // 下面 once('error', onError) 只负责连接阶段的失败上报。
    socket.on('error', () => {});

    const onConnect = () => {
      clearTimeout(timer);
      socket.off('error', onError);
      socket.setNoDelay(true);
      resolve(socket);
    };
    const onError = (err) => {
      clearTimeout(timer);
      socket.off('connect', onConnect);
      socket.destroy();
      reject(err);
    };

    const timer = setTimeout(() => {
      socket.off('connect', onConnect);
      socket.off('error', onError);
      socket.destroy();
      const err = new Error(`${host}:${port} 连接超时（${timeoutMs}ms）`);
      err.code = 'ETIMEDOUT';
      reject(err);
    }, timeoutMs);

    socket.once('connect', onConnect);
    socket.once('error', onError);
  });
}

/**
 * 解析 authority：host、host:port、[v6]、[v6]:port。defaultPort 为 null 时要求显式端口。
 */
function parseAuthority(authority, defaultPort) {
  let host;
  let portText = '';

  if (authority.startsWith('[')) {
    const end = authority.indexOf(']');
    if (end === -1) return null;
    host = authority.slice(1, end);
    const rest = authority.slice(end + 1);
    if (rest !== '' && !rest.startsWith(':')) return null;
    portText = rest.slice(1);
  } else {
    const colon = authority.indexOf(':');
    host = colon === -1 ? authority : authority.slice(0, colon);
    portText = colon === -1 ? '' : authority.slice(colon + 1);
  }

  if (host === '' || /[\s@/?#\\]/.test(host)) return null;
  if (portText === '') {
    return defaultPort === null ? null : { host, port: defaultPort, text: authority };
  }
  if (!/^\d{1,5}$/.test(portText)) return null;
  const port = Number(portText);
  if (port < 1 || port > 65535) return null;
  return { host, port, text: authority };
}

// ---------------------------------------------------------------------------
// DNS 缓存
// ---------------------------------------------------------------------------

/**
 * 带 TTL 的正/负向 DNS 缓存，作为 net.connect 的 lookup 使用。
 * 目的：减少 dns.lookup 对 libuv 线程池（默认 4 线程，且与 fs/crypto 共用）的占用。
 * 同一个域名在一个页面里可能被解析几十次，解析器变慢或失败时这些请求会互相排队，
 * 表现为“整个服务变慢”而不是报错。ttlMs 传 0 即完全不缓存。
 *
 * 注意：net.connect 在 autoSelectFamily（默认开启）下会以 { all: true } 调用 lookup，
 * 此时必须回 [{ address, family }] 数组，回单地址形式会让 Node 报 Invalid IP address。
 */
function createDnsLookup(ttlMs) {
  const entries = new Map();

  const get = (key) => {
    const entry = entries.get(key);
    if (entry === undefined) return null;
    if (entry.expiresAt <= Date.now()) {
      entries.delete(key);
      return null;
    }
    return entry.value;
  };

  const set = (key, value, ttl) => {
    if (ttl <= 0) return;
    if (entries.size >= DNS_CACHE_MAX_ENTRIES) {
      // Map 保持插入顺序，直接淘汰最早写入的一条
      entries.delete(entries.keys().next().value);
    }
    entries.set(key, { value, expiresAt: Date.now() + ttl });
  };

  return function cachedLookup(hostname, options, callback) {
    // IP 字面量无需缓存（net.connect 也不会为它调到这里）
    if (ttlMs <= 0 || net.isIP(hostname)) return dns.lookup(hostname, options, callback);

    const all = Boolean(options?.all);
    const key = `${hostname}|${options?.family ?? 0}|${options?.hints ?? 0}|${all}`;
    const hit = get(key);

    if (hit) {
      // 缓存命中不回表，直接下一 tick 回调（同步回调会让调用方重入内部状态）
      return process.nextTick(() => {
        if (hit.error) callback(hit.error);
        else if (all) callback(null, hit.addresses.map((entry) => ({ ...entry })));
        else callback(null, hit.address, hit.family);
      });
    }

    dns.lookup(hostname, options, (err, address, family) => {
      if (err) set(key, { error: err }, DNS_NEGATIVE_TTL_MS);
      else if (all) set(key, { addresses: address }, ttlMs);
      else set(key, { address, family }, ttlMs);
      callback(err, address, family);
    });
  };
}

module.exports = {
  KEEPALIVE_INITIAL_DELAY_MS,
  HANDSHAKE_TIMEOUT_MS,
  DROP_LOG_INTERVAL_MS,
  log,
  fail,
  installProcessGuards,
  loadSecret,
  writeTo,
  endSoon,
  rejectSocket,
  relay,
  attachDropLog,
  SocketReader,
  ipv6ToString,
  formatTarget,
  dial,
  parseAuthority,
  createDnsLookup,
};
