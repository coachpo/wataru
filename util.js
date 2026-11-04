'use strict';

/**
 * 通用工具：日志、socket 读写与转发、按需读取、TCP 拨号、DNS 缓存、
 * 以及 server.js 与 client.js 共用的命令行解析与进程启动样板。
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

// 两端共用的默认值（命令行帮助里的文字与此保持一致）。
const DEFAULT_CONNECT_TIMEOUT_MS = 15_000;
const DEFAULT_MAX_CONNECTIONS = 1024;

// 只置 true、不取值的选项。
const BOOLEAN_FLAGS = new Set(['help']);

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
  throw new Error(`必须设置${name}`);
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
 * 或直接抛错。这里统一改成“不写、不报错”——调用方从不关心到底写了没写。
 */
function writeTo(socket, payload) {
  if (!isWritable(socket)) return;
  socket.write(payload);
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
 * 双向转发；正常结束由 pipe 排空，异常关闭清理另一侧，错误传播为失败而非正常 EOF。
 * 两个对象都开 allowHalfOpen：对端 FIN 只关它那一半，所以半关闭可以穿过隧道继续传数据。
 */
function relay(a, b) {
  const failPeer = (source, peer, err) => {
    source.unpipe(peer);
    peer.unpipe(source);
    if (peer.destroyed) {
      // 分帧流可能正等待 TLS close；再次 destroy 仍须能取消该等待。
      peer.destroy(err);
      return;
    }
    if (peer instanceof net.Socket && !peer.encrypted && !peer.writableEnded && typeof peer.resetAndDestroy === 'function') {
      // 普通 destroy(err) 仍可能在 TCP 线上发送 FIN；用 RST 告知应用数据不完整。
      // end() 已请求 shutdown 时不能再 reset；libuv 不支持两者混用。
      try { peer.resetAndDestroy(); }
      catch { peer.destroy(err); }
    } else {
      peer.destroy(err);
    }
  };
  const onClose = (source, peer, hadError) => {
    // 源连接已正常结束，不代表对端已排空最后一次写入或认证结束记录。
    // pipe 已负责 end()，让对端完成自己的写侧和待读数据后自行关闭。
    const graceful = !hadError && !source.errored && source.readableEnded && source.writableFinished;
    if (!graceful) peer.destroy();
  };
  a.on('error', (err) => failPeer(a, b, err));
  b.on('error', (err) => failPeer(b, a, err));
  a.on('close', (hadError) => onClose(a, b, hadError));
  b.on('close', (hadError) => onClose(b, a, hadError));
  a.pipe(b);
  b.pipe(a);
}

/**
 * 明确拒绝一个连接：用 RST 结束，而不是温柔的 FIN。
 * 用于“这不是本协议的客户端”这类情况：RST 让对端立刻知道连接被拒，
 * 也避免扫描器把半开连接留在 FIN_WAIT_2 里。
 */
function rejectSocket(socket) {
  if (socket.destroyed) return;
  if (!socket.encrypted && !socket.writableEnded && typeof socket.resetAndDestroy === 'function') socket.resetAndDestroy();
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
function dial({ host, port, timeoutMs, lookup, signal }) {
  return new Promise((resolve, reject) => {
    const abortError = () => signal.reason ?? Object.assign(new Error('连接已取消'), { code: 'ABORT_ERR' });
    if (signal?.aborted) {
      reject(abortError());
      return;
    }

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

    const cleanup = () => {
      clearTimeout(timer);
      socket.off('connect', onConnect);
      socket.off('error', onError);
      signal?.removeEventListener('abort', onAbort);
    };
    const onConnect = () => {
      cleanup();
      socket.setNoDelay(true);
      resolve(socket);
    };
    const onError = (err) => {
      cleanup();
      socket.destroy();
      reject(err);
    };
    const onAbort = () => onError(abortError());

    const timer = setTimeout(() => {
      const err = new Error(`${host}:${port} 连接超时（${timeoutMs}ms）`);
      err.code = 'ETIMEDOUT';
      onError(err);
    }, timeoutMs);

    socket.once('connect', onConnect);
    socket.once('error', onError);
    signal?.addEventListener('abort', onAbort, { once: true });
    // 自定义 lookup 可能在 net.connect 返回前同步取消。
    if (signal?.aborted) onAbort();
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

// ---------------------------------------------------------------------------
// 命令行与进程启动样板（server.js / client.js 共用）
// ---------------------------------------------------------------------------

/**
 * 通用参数解析。flags 是「选项 → 结果字段」的映射，例如 { '-p': 'port', '--port': 'port' }；
 * BOOLEAN_FLAGS 里的字段只置 true、不取值。支持 `--flag value` 与 `--flag=value` 两种写法。
 */
function parseArgv(argv, flags) {
  const out = {};
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    const eq = arg.indexOf('=');
    const flag = eq === -1 ? arg : arg.slice(0, eq);
    const key = flags[flag];
    if (key === undefined) throw new Error(`未知参数 ${flag}（TLS 传输不再支持旧 password 选项）`);
    if (BOOLEAN_FLAGS.has(key)) {
      out[key] = true;
      continue;
    }
    if (eq !== -1) {
      out[key] = arg.slice(eq + 1);
      continue;
    }
    i += 1;
    if (i >= argv.length) throw new Error(`参数 ${flag} 缺少取值`);
    out[key] = argv[i];
  }
  return out;
}

function parsePort(value, name) {
  const port = Number.parseInt(value, 10);
  if (!Number.isInteger(port) || port < 0 || port > 65535) throw new Error(`${name}不合法: ${value}`);
  return port;
}

function parsePositiveInt(value, name) {
  const number = Number.parseInt(value, 10);
  if (!Number.isInteger(number) || number <= 0) throw new Error(`${name}不合法: ${value}`);
  return number;
}

function parseNonNegativeInt(value, name) {
  const number = Number.parseInt(value, 10);
  if (!Number.isInteger(number) || number < 0) throw new Error(`${name}不合法: ${value}`);
  return number;
}

/** 两端共用的监听与资源配置；身份和凭据由 config.js 维护。 */
function loadCommonConfig(args, { defaultHost, defaultPort, portName }) {
  const host = args.host ?? process.env.TUNNEL_HOST ?? defaultHost;
  const port = parsePort(args.port ?? process.env.TUNNEL_PORT ?? defaultPort, portName);
  const connectTimeoutMs = parsePositiveInt(
    args.connectTimeoutMs ?? process.env.TUNNEL_CONNECT_TIMEOUT_MS ?? DEFAULT_CONNECT_TIMEOUT_MS,
    '连接超时(毫秒)',
  );
  const maxConnections = parseNonNegativeInt(
    args.maxConnections ?? process.env.TUNNEL_MAX_CONNECTIONS ?? DEFAULT_MAX_CONNECTIONS,
    '连接上限',
  );

  return { host, port, connectTimeoutMs, maxConnections };
}

function isLoopbackHost(host) {
  return host === '127.0.0.1' || host === '::1' || host === 'localhost';
}

/**
 * 两端共用的监听与生命周期管理：连接上限、被拒日志聚合、启动期/运行期错误分级、信号退出。
 * 每个连接的常驻 error 监听和 ``serve`` 的异常兜底也在这里，两端行为保持一致。
 */
function startService({ host, port, maxConnections, serve, onListening, serverFactory }) {
  const connections = new Set();
  const track = (client) => {
    if (connections.has(client)) return;
    client.on('error', () => {});
    connections.add(client);
    client.once('close', () => connections.delete(client));
  };
  const accept = (client) => {
    track(client);
    Promise.resolve()
      .then(() => serve(client))
      .catch((err) => {
        log(`会话异常 ${client.remoteAddress}: ${err.message}`);
        client.destroy();
      });
  };
  const server = serverFactory ? serverFactory(accept) : net.createServer(
    { keepAlive: true, keepAliveInitialDelay: KEEPALIVE_INITIAL_DELAY_MS, allowHalfOpen: true }, accept,
  );
  // TLS 工厂在安全握手后交付 TLSSocket；不要持有被 TLSWrap 接管的原始 socket。
  // 未完成的 TLS 握手由 TLSServer 的 handshakeTimeout 管理；退出进程也会关闭其 fd。

  // 注意：net.js 的判定是 `maxConnections != null && _connections >= maxConnections`，
  // 所以赋 0 不是“不限制”而是“全部拒绝”。0 留作不限制，保持默认的 undefined。
  if (maxConnections > 0) server.maxConnections = maxConnections;
  attachDropLog(server);

  let listening = false; // 已成功监听；用于区分启动期与运行期错误

  server.on('listening', () => {
    listening = true;
    onListening();
  });

  // 只有启动阶段失败才致命（端口被占、参数非法等没有自愈可能）；运行期的监听错误记一行继续服务，
  // 不能因为一次 accept 失败就退整进程。
  // 注：fd 用尽（EMFILE/ENFILE）不会走到这里——libuv 自己会暂停 accept 并在 fd 释放后恢复。
  server.on('error', (err) => {
    if (!listening) {
      if (err.code === 'EADDRINUSE') fail(`端口 ${port} 已被占用`);
      else fail(err.message);
      return;
    }
    log(`监听错误 ${err.code || err.message}（已忽略，继续服务）`);
  });

  server.listen(port, host);

  const shutdown = (signal) => {
    log(`收到 ${signal}，正在关闭…`);
    server.close();
    for (const client of connections) client.destroy();
    process.exit(0);
  };
  process.on('SIGINT', () => shutdown('SIGINT'));
  process.on('SIGTERM', () => shutdown('SIGTERM'));

  return server;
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
  parseArgv,
  parsePositiveInt,
  parseNonNegativeInt,
  parsePort,
  loadCommonConfig,
  isLoopbackHost,
  startService,
};
