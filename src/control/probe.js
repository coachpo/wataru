'use strict';

const { once } = require('node:events');
const http = require('node:http');
const net = require('node:net');
const tls = require('node:tls');
const { formatTarget } = require('../shared/address.js');
const { SocketReader } = require('../shared/socket-reader.js');
const { encodeTarget } = require('../tunnel/protocol.js');

const TEMPORARY = new Set(['ECONNREFUSED', 'ETIMEDOUT', 'ENETUNREACH', 'EHOSTUNREACH', 'EAI_AGAIN', 'ECONNRESET']);
// 代理检查结束后只留短暂的关闭窗口，不能因源站不关连接等满整项期限。
const PROXY_DRAIN_MS = 2_000;

function failure(code) {
  return Object.assign(new Error(code), { code });
}

function checkCases({ mode, cases, probeID }, fixed) {
  const invalid = () => failure('ERR_PROBE_CONFIG');
  if (typeof probeID !== 'string' || !probeID || !Array.isArray(cases)) throw invalid();
  // 模式由正在监听的入口决定，绝不能向固定 TCP 服务误发 HTTP 或 SOCKS 协商字节。
  if (fixed) {
    const [item] = cases;
    if (mode !== 'fixed' || cases.length !== 1 || item?.protocol !== 'TCP' ||
        typeof item.caseID !== 'string' || !item.caseID || item.url != null ||
        item.expectedStatus != null || item.expectedText != null) throw invalid();
    return [{ caseID: item.caseID, protocol: item.protocol }];
  }
  const required = mode === 'full' ? ['SOCKS5', 'HTTP', 'CONNECT'] : ['CONNECT'];
  if (!['quick', 'full'].includes(mode) || cases.length !== required.length ||
      !required.every((p) => cases.some((c) => c?.protocol === p))) {
    throw invalid();
  }
  const ids = new Set();
  return cases.map(({ caseID, protocol, url, expectedStatus = 200, expectedText }) => {
    if (typeof caseID !== 'string' || !caseID || ids.has(caseID) ||
        !Number.isInteger(expectedStatus) || expectedStatus < 200 || expectedStatus > 599 ||
        (expectedText != null && typeof expectedText !== 'string')) throw invalid();
    ids.add(caseID);
    // WHATWG URL 会自动修正缺少 // 的输入；诊断仅接受明确的完整检查网址。
    if (typeof url !== 'string' || !/^https?:\/\/[^/]/i.test(url) || /[\s\\]/.test(url)) throw invalid();
    const target = URL.parse(url);
    // OPEN 用一个字节记录域名长度。整轮先核对 URL 规范化后的主机名，不计端口、路径或查询。
    if (!target || Buffer.byteLength(target.hostname) > 255 || target.username || target.password || target.port === '0' ||
        (protocol === 'HTTP' && target.protocol !== 'http:') ||
        (protocol === 'CONNECT' && target.protocol !== 'https:')) throw invalid();
    target.hash = '';
    return { caseID, protocol, target, expectedStatus, expectedText };
  });
}

async function negotiate(socket, protocol, host, port) {
  const reader = new SocketReader(socket);
  try {
    if (protocol === 'SOCKS5') {
      socket.write(Buffer.from([5, 1, 0]));
      const [version, method] = await reader.read(2);
      if (version !== 5 || method !== 0) throw failure('ERR_SOCKS_METHOD');
      // SOCKS5h 直接发送域名；本项目的入口固定回复 IPv4 绑定地址。
      socket.write(Buffer.concat([Buffer.from([5, 1, 0]), encodeTarget(host, port)]));
      const reply = await reader.read(10);
      if (reply[0] !== 5 || reply[1] !== 0 || reply[3] !== 1) throw failure('ERR_SOCKS_CONNECT');
    } else {
      const authority = formatTarget({ host, port });
      socket.write(`CONNECT ${authority} HTTP/1.1\r\nHost: ${authority}\r\n\r\n`);
      const reply = await reader.waitFor(() => {
        const end = reader.buffered().indexOf('\r\n\r\n');
        return end < 0 ? null : reader.take(end + 4);
      });
      if (!reply.toString('latin1').startsWith('HTTP/1.1 200 ')) throw failure('ERR_PROXY_CONNECT');
    }
  } finally {
    socket.pause();
    for (const chunk of reader.release().reverse()) socket.unshift(chunk);
  }
}

async function getResponse(socket, { protocol, target }, signal) {
  // 只使用已接通的代理连接。agent:false 会另建默认 Agent，忽略此处的连接工厂。
  const request = http.request({
    method: 'GET',
    path: protocol === 'HTTP' ? target.href : target.pathname + target.search,
    headers: { Host: target.host, Connection: 'close', 'Accept-Encoding': 'identity' },
    createConnection: () => socket,
  });
  request.on('error', () => {});
  // SOCKS5 协商交还的明文 socket 仍停读；等 HTTP 解析器接手再恢复。
  if (socket.isPaused()) request.once('socket', (stream) => stream.resume());
  const ready = once(request, 'response', { signal });
  request.end();
  const [response] = await ready;
  return response;
}

// 只保留可能跨块匹配的尾部。提前匹配也要读完响应，不能把截断的正文判为通过。
async function matches(response, expectedText) {
  const needle = expectedText ? Buffer.from(expectedText) : null;
  let matched = !needle;
  let tail = Buffer.alloc(0);
  try {
    for await (const chunk of response) {
      if (matched) continue;
      const input = tail.length ? Buffer.concat([tail, chunk]) : chunk;
      matched = input.includes(needle);
      if (!matched) tail = input.subarray(Math.max(0, input.length - needle.length + 1));
    }
  } catch {
    throw failure('ERR_INCOMPLETE_RESPONSE');
  }
  if (!response.complete) throw failure('ERR_INCOMPLETE_RESPONSE');
  return matched;
}

async function runCase({ host, port, register, onProgress, probe, signal: parent }, item) {
  const { target, protocol, caseID, expectedStatus, expectedText } = item;
  const id = { probeID: probe.probeID, caseID, protocol };
  const started = performance.now();
  let stage = 'LOCAL';
  let gatewayFailure;
  let httpStatus;
  let socket;
  let paired = false;
  let unregister;
  const deadline = new AbortController();
  const budgetMs = probe.deadlineMs ?? 75_000;
  const timeout = setTimeout(() => deadline.abort(), budgetMs);
  const signal = parent ? AbortSignal.any([parent, deadline.signal]) : deadline.signal;
  const fixed = protocol === 'TCP' ? Promise.withResolvers() : null;
  const close = () => socket?.destroy(failure(parent?.aborted ? 'ABORT_ERR' : 'ETIMEDOUT'));

  function onStage(event) {
    if (gatewayFailure || signal.aborted) return;
    stage = event.stage;
    if (event.code || event.resultByte) {
      gatewayFailure = event;
      fixed?.resolve();
    } else if (event.connected) {
      fixed.resolve();
    } else onProgress({ ...id, stage });
  }

  let code;
  try {
    onProgress({ ...id, stage });
    signal.throwIfAborted();
    // host 来自 server.address()（通配地址转回环）。预绑定使第一刻就能按四元组识别检查。
    socket = new net.Socket({ handle: new net.BoundSocket({ host }) });
    socket.on('error', () => {});
    const accepted = register(socket, { ...id, host, port, onStage, signal });
    const connected = once(socket, 'connect', { signal });
    const disconnected = once(socket, 'close', { signal }).then(() => { throw failure('ECONNRESET'); });
    socket.connect({ host, port });
    [unregister] = await Promise.race([Promise.all([accepted, connected]), disconnected]);
    paired = true;
    signal.throwIfAborted();
    signal.addEventListener('abort', close, { once: true });
    if (fixed) {
      // 只等本次连接的 OPEN/RESULT 成功交接，不写入、不等待任何应用数据。
      await Promise.race([fixed.promise, disconnected]);
    } else {
      const hostname = target.hostname.replace(/^\[|\]$/g, '');
      if (protocol !== 'HTTP') {
        await negotiate(socket, protocol, hostname, Number(target.port || (target.protocol === 'https:' ? 443 : 80)));
        signal.throwIfAborted();
      }
      if (target.protocol === 'https:') {
        // 只在本次代理 socket 内协商目标 TLS，既不借用出口 CA，也不在本机解析目标。
        socket = tls.connect({
          socket, host: hostname, servername: net.isIP(hostname) ? undefined : hostname,
          rejectUnauthorized: true,
          checkServerIdentity: (_, cert) => tls.checkServerIdentity(hostname, cert),
        });
        socket.on('error', () => {});
        await once(socket, 'secureConnect', { signal });
      }
      signal.throwIfAborted();
      const response = await getResponse(socket, item, signal);
      httpStatus = response.statusCode;
      if (!await matches(response, expectedText)) code = 'ERR_BODY_MISMATCH';
      if (httpStatus !== expectedStatus) code = 'ERR_HTTP_STATUS';
      // 本机代理自行返回的 502/504 即使与预期状态相同，也不是目标站点的有效响应。
      if (stage !== 'RESPONSE') code = 'ERR_PROXY_RESPONSE';
    }
  } catch (error) {
    code = error.code || 'ERR_PROBE';
  } finally {
    clearTimeout(timeout);
    signal.removeEventListener('abort', close);
    if (unregister && !signal.aborted) {
      const remaining = Math.max(1, budgetMs - (performance.now() - started));
      const draining = unregister({ socket, remainingMs: fixed ? remaining : Math.min(remaining, PROXY_DRAIN_MS) });
      // 固定检查不等目标发言；代理检查则要让前一项有机会释放出口名额再发下一项。
      if (!fixed) await draining;
    } else {
      // 排队中的 TCP 连接在本端 close 后仍可能被 accept。此前取消只发 FIN，保持四元组
      // 登记到接入方看到取消并销毁它，否则迟到的检查会被固定入口当成业务发起拨号。
      if (!paired && signal.aborted) socket?.end();
      else socket?.destroy();
      unregister?.();
    }
  }
  if (gatewayFailure) {
    httpStatus = undefined;
    code = gatewayFailure.resultByte ? 'ERR_TARGET' : gatewayFailure.code;
  }
  if (deadline.signal.aborted) code = 'ETIMEDOUT';
  if (parent?.aborted) code = 'ABORT_ERR';
  return {
    ...id, stage, code, httpStatus, resultByte: gatewayFailure?.resultByte,
    outcome: parent?.aborted ? 'cancelled' : code ? 'failed' : 'succeeded',
    elapsedMs: Math.round(performance.now() - started), finishedAt: new Date().toISOString(),
    retryable: stage === 'TCP/TLS' && TEMPORARY.has(code),
  };
}

/** 每项新建一条独立本机连接。取消后不再启动剩余检查，未执行项不生成结果。 */
async function runProbe(options) {
  const results = [];
  for (const item of checkCases(options.probe, options.fixed)) {
    if (options.signal?.aborted) break;
    const result = await runCase(options, item);
    results.push(result);
    options.onProgress(result);
  }
  return { probeID: options.probe.probeID, results };
}

module.exports = { runProbe };
