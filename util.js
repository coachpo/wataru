'use strict';

const net = require('node:net');
const dns = require('node:dns');
const fs = require('node:fs');

// TCP keepalive 只能探测当前这一跳；跨转发器的存活检查在已认证的 TLS 中进行。
const KEEPALIVE_INITIAL_DELAY_MS = 30_000;

// 握手阶段（读首个字节、协议解析、SOCKS5 协商、隧道握手）的空闲上限，进入隧道后取消。
const HANDSHAKE_TIMEOUT_MS = 30_000;

// 连接被上限拒绝（drop）与握手失败日志的聚合窗口。
const DROP_LOG_INTERVAL_MS = 10_000;

// 系统查询提交后无法撤销；只向 libuv 提交线程池规模的工作，后续请求留在可取消队列。
const DNS_LOOKUP_CONCURRENCY = Math.min(1024, Math.max(1, Number.parseInt(process.env.UV_THREADPOOL_SIZE ?? '4', 10) || 1));
const DNS_NEGATIVE_TTL_MS = 5_000;
const DNS_CACHE_MAX_ENTRIES = 1024;

const DEFAULT_CONNECT_TIMEOUT_MS = 15_000;
const DEFAULT_HEARTBEAT_TIMEOUT_MS = 90_000;
const DEFAULT_STALL_TIMEOUT_MS = 300_000;
const DEFAULT_MAX_CONNECTIONS = 1024;

const BOOLEAN_FLAGS = new Set(['help']);

let logSinkBroken = false;
let logPaused = false;
let skippedLogs = 0;

// 日志管道断开时只停止记录，避免 EPIPE 中断代理。
process.stdout.on('error', () => {
  logSinkBroken = true;
});
process.stderr.on('error', () => {});

function log(message) {
  if (logSinkBroken) return;
  // 管道读端暂停时不能把后续每条连接日志无限积在 Writable 中。
  if (logPaused) {
    skippedLogs += 1;
    return;
  }
  if (!process.stdout.write(`${new Date().toISOString()} ${message}\n`)) {
    logPaused = true;
    process.stdout.once('drain', () => {
      logPaused = false;
      const count = skippedLogs;
      skippedLogs = 0;
      if (count) log(`日志输出恢复，背压期间跳过 ${count} 条`);
    });
  }
}

function fail(message) {
  process.stderr.write(`${new Date().toISOString()} 错误: ${message}\n`);
  process.exit(1);
}

/** 进程级兜底：记日志后用非 0 退出码结束，交由监督者（launchd/systemd/daemon.js）重启。 */
function installProcessGuards() {
  process.on('uncaughtException', (err) => fail(`未捕获异常: ${err?.stack ?? err}`));
  process.on('unhandledRejection', (reason) => fail(`未处理的 Promise 拒绝: ${reason?.stack ?? reason}`));
}

/** 文件只去掉末尾一个换行，保留其余字节供凭据格式校验。 */
function loadSecret({ value, file, envValue, name }) {
  if (value !== undefined && value !== null) return String(value);
  if (file !== undefined && file !== null) {
    const text = fs.readFileSync(file, 'utf8');
    return text.replace(/\r?\n$/, '');
  }
  if (envValue !== undefined) return envValue;
  throw new Error(`必须设置${name}`);
}

function isWritable(socket) {
  return !socket.destroyed && !socket.writableEnded;
}

/** 仅用于有限的协商数据，连续正文由流的背压机制发送。 */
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

/** TLS 可以先于应用消费完毕关闭，排空和半关闭的期限必须跟随实际的 TCP 端点。 */
function pipeToPeer(source, socket, timeoutMs, abort) {
  if (!(socket instanceof net.Socket) || socket.encrypted) {
    source.pipe(socket);
    return;
  }
  let timer;
  const clear = () => {
    clearTimeout(timer);
    timer = null;
  };
  const wait = (reason) => {
    if (timer || socket.destroyed) return;
    timer = setTimeout(() => {
      const error = Object.assign(new Error(`${reason}（${timeoutMs}ms）`), { code: 'ETIMEDOUT' });
      if (source.destroyed) log(`转发中断 ${socket.remoteAddress}:${socket.remotePort}: ${error.message}`);
      abort(source, socket, error);
      source.destroy(error);
    }, timeoutMs).unref();
  };
  source.on('pause', () => {
    if (socket.writableNeedDrain) wait('TCP 写入背压未解除');
  });
  source.once('end', () => {
    if (!isWritable(socket)) return;
    if (socket.writableLength === 0) {
      socket.end();
      return;
    }
    // 空写的回调排在所有正文之后。未排空前保持可 reset，避免先 end() 再超时
    // destroy() 让 TCP 以普通 FIN 交付截断的前缀。
    wait('TCP 写入未排空');
    socket.write(Buffer.alloc(0), (error) => {
      if (error || !isWritable(socket)) return;
      socket.end();
    });
  });
  socket.on('drain', () => { if (!source.readableEnded) clear(); });
  socket.once('finish', () => {
    clear();
    if (socket.readableEnded) return;
    wait('半关闭后无数据进展');
    socket.on('data', () => timer?.refresh());
    socket.once('end', clear);
  });
  socket.once('close', clear);
  source.pipe(socket, { end: false });
}

/** 正常结束由 pipe 排空，异常关闭清理另一侧，错误传播为失败。 */
function relay(a, b, stallTimeoutMs = DEFAULT_STALL_TIMEOUT_MS) {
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
    const graceful = !hadError && !source.errored && source.readableEnded && source.writableFinished;
    if (!graceful) peer.destroy();
  };
  a.on('error', (err) => failPeer(a, b, err));
  b.on('error', (err) => failPeer(b, a, err));
  a.on('close', (hadError) => onClose(a, b, hadError));
  b.on('close', (hadError) => onClose(b, a, hadError));
  pipeToPeer(a, b, stallTimeoutMs, failPeer);
  pipeToPeer(b, a, stallTimeoutMs, failPeer);
}

/** 只对尚未请求 shutdown 的普通 TCP 使用 RST。 */
function rejectSocket(socket) {
  if (socket.destroyed) return;
  if (!socket.encrypted && !socket.writableEnded && typeof socket.resetAndDestroy === 'function') socket.resetAndDestroy();
  else socket.destroy();
}

/** 达到连接上限后被拒的连接按窗口聚合记一行，避免洪峰刷爆日志。 */
function attachDropLog(server, maxConnections = server.maxConnections) {
  let dropped = 0;
  let timer = null;
  server.on('drop', () => {
    dropped += 1;
    if (timer !== null) return;
    timer = setTimeout(() => {
      log(`连接数已达上限 ${maxConnections}，${dropped} 个新连接被拒绝`);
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
    this.error = socket.errored ?? null;
    this.ended = socket.readableEnded || socket.destroyed;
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

  /** 让协议解析器完整读到用于分流的首字节。 */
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
    let lookupController;
    try {
      socket = net.connect({
        host,
        port,
        keepAlive: true,
        keepAliveInitialDelay: KEEPALIVE_INITIAL_DELAY_MS,
        lookup: lookup && ((hostname, options, callback) => {
          // 共享解析器使用第四个参数解除单次等待，其他查询仍能继续。
          lookupController = new AbortController();
          return lookup(hostname, options, callback, lookupController.signal);
        }),
        // 对端 FIN 只关闭它那一半：不自动 end 我们的写侧，否则后续写入会变成 EPIPE 销毁。
        allowHalfOpen: true,
      });
    } catch (err) {
      lookupController?.abort();
      reject(err);
      return;
    }

    // 常驻 error 监听：socket 的异步错误（对端 RST、EPIPE 等）不能变成未捕获异常。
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
      lookupController?.abort();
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

/**
 * 作为 net.connect 的 lookup 使用。相同查询共享在途工作，ttlMs 为 0 时逐次独立解析。
 * 等待者由各自的拨号期限和取消信号管理，最后一人离开即放弃该批次。
 */
function createDnsLookup(ttlMs, concurrency = DNS_LOOKUP_CONCURRENCY) {
  const entries = new Map();
  const pending = new Map();
  const queue = new Set();
  let active = 0;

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
    if (entries.size >= DNS_CACHE_MAX_ENTRIES) {
      // Map 保持插入顺序，直接淘汰最早写入的一条
      entries.delete(entries.keys().next().value);
    }
    entries.set(key, { value, expiresAt: Date.now() + ttl });
  };

  function complete(job, result) {
    active -= 1;
    // 已放弃的系统查询仍会回调，不得删除同名新查询或覆盖恢复后的地址。
    if (job.waiters.size) {
      if (job.key !== null) {
        pending.delete(job.key);
        if (!result.error) set(job.key, result, ttlMs);
        else if (result.error.code === 'ENOTFOUND') set(job.key, result, DNS_NEGATIVE_TTL_MS);
      }
      for (const receive of job.waiters) receive(result);
    }
    pump();
  }

  function pump() {
    while (active < concurrency && queue.size) {
      const job = queue.values().next().value;
      queue.delete(job);
      active += 1;
      const done = (error, address, family) => process.nextTick(complete, job, { error, address, family });
      // 排队后启动时已离开 net.connect 的调用栈，同步解析异常也要交回原请求。
      try { dns.lookup(job.hostname, job.options, done); }
      catch (error) { done(error); }
    }
  }

  return function cachedLookup(hostname, options, callback, signal) {
    if (net.isIP(hostname)) return dns.lookup(hostname, options, callback);
    const all = Boolean(options?.all);
    const key = ttlMs > 0 ? `${hostname}|${options?.family ?? 0}|${options?.hints ?? 0}|${all}` : null;

    const deliver = ({ error, address, family }) => {
      if (signal?.aborted) return;
      if (error) callback(error);
      // autoSelectFamily 需要完整的地址列表，各次拨号不得共享可变数组或地址对象。
      else if (all) callback(null, address.map((entry) => ({ ...entry })));
      else callback(null, address, family);
    };
    const hit = key !== null && get(key);
    if (hit) return process.nextTick(deliver, hit);

    let job = pending.get(key);
    if (!job) {
      job = { key, hostname, options, waiters: new Set() };
      if (key !== null) pending.set(key, job);
      queue.add(job);
    }
    const cancel = () => {
      job.waiters.delete(receive);
      if (job.waiters.size) return;
      if (key !== null) pending.delete(key);
      queue.delete(job);
    };
    const receive = (result) => {
      signal?.removeEventListener('abort', cancel);
      deliver(result);
    };
    job.waiters.add(receive);
    signal?.addEventListener('abort', cancel, { once: true });
    pump();
  };
}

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
    if (key === undefined) throw new Error(`未知参数 ${flag}`);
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
  const port = parseNonNegativeInt(value, name);
  if (port > 65535) throw new Error(`${name}不合法: ${value}`);
  return port;
}

function parsePositiveInt(value, name) {
  const number = parseNonNegativeInt(value, name);
  if (!number) throw new Error(`${name}不合法: ${value}`);
  return number;
}

function parseNonNegativeInt(value, name) {
  const number = Number(value);
  if (!/^\d+$/.test(value) || !Number.isSafeInteger(number)) throw new Error(`${name}不合法: ${value}`);
  return number;
}

function parseTimeout(value, name) {
  const ms = parsePositiveInt(value, name);
  // 超过 Node 定时器范围会被钳到 1ms，导致所有建链或探测立即超时。
  if (ms > 2_147_483_647) throw new Error(`${name}超过定时器范围: ${value}`);
  return ms;
}

/** 两端共用的监听与资源配置；身份和凭据由 config.js 维护。 */
function loadCommonConfig(args, { defaultHost, defaultPort, portName }) {
  const host = args.host ?? process.env.TUNNEL_HOST ?? defaultHost;
  const port = parsePort(args.port ?? process.env.TUNNEL_PORT ?? defaultPort, portName);
  const connectTimeoutMs = parseTimeout(
    args.connectTimeoutMs ?? process.env.TUNNEL_CONNECT_TIMEOUT_MS ?? DEFAULT_CONNECT_TIMEOUT_MS,
    '连接超时(毫秒)',
  );
  const heartbeatTimeoutMs = parseTimeout(
    args.heartbeatTimeoutMs ?? process.env.TUNNEL_HEARTBEAT_TIMEOUT_MS ?? DEFAULT_HEARTBEAT_TIMEOUT_MS,
    '隧道存活超时(毫秒)',
  );
  const stallTimeoutMs = parseTimeout(
    args.stallTimeoutMs ?? process.env.TUNNEL_STALL_TIMEOUT_MS ?? DEFAULT_STALL_TIMEOUT_MS,
    '无进展超时(毫秒)',
  );
  const maxConnections = parseNonNegativeInt(
    args.maxConnections ?? process.env.TUNNEL_MAX_CONNECTIONS ?? DEFAULT_MAX_CONNECTIONS,
    '连接上限',
  );

  return { host, port, connectTimeoutMs, heartbeatTimeoutMs, stallTimeoutMs, maxConnections };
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
    const trackUpstream = (upstream) => {
      // 双向 END 可早于目标 TCP 的最后一次 drain。此时仍占用一个出口名额。
      client.once('close', () => {
        if (upstream.destroyed) return;
        track(upstream);
        if (maxConnections > 0) {
          server.maxConnections--;
          upstream.once('close', () => { server.maxConnections++; });
        }
      });
    };
    Promise.resolve()
      .then(() => serve(client, trackUpstream))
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

  // Node 的 0 会拒绝全部连接，CLI 配置为 0 时保留未设置的状态。
  if (maxConnections > 0) server.maxConnections = maxConnections;
  attachDropLog(server, maxConnections);

  let listening = false; // 已成功监听；用于区分启动期与运行期错误

  server.on('listening', () => {
    listening = true;
    const address = server.address();
    onListening(address.port);
    if (process.connected) process.send({ type: 'listening', host, port: address.port });
  });

  // 启动失败交给监管者处理。运行中的单次 accept 错误不能中断其他会话。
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
  if (process.env.SIMPLE_TUNNEL_SUPERVISED === '1' && process.send) {
    process.once('disconnect', () => shutdown('disconnect'));
  }

  return server;
}

module.exports = {
  KEEPALIVE_INITIAL_DELAY_MS,
  DEFAULT_HEARTBEAT_TIMEOUT_MS,
  DEFAULT_STALL_TIMEOUT_MS,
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
  parseTimeout,
  parseNonNegativeInt,
  parsePort,
  loadCommonConfig,
  isLoopbackHost,
  startService,
};
