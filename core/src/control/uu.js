'use strict';

const { spawn } = require('node:child_process');
const { createInterface } = require('node:readline');

// uu-client 机器接口的版本。参数、事件或字段不兼容时双方都会改变它。
const CONTROL = 1;
const COMMAND_LIMIT_MS = { login: 305_000, devices: 18_000, logout: 5_000, status: 5_000, version: 5_000 };
// 组件没有在上面的期限内应答时的错误。Mac 睡眠的时间只计入这里的定时器，组件自己的期限可能还没到。
const OVERDUE = { login: 'ERR_UU_LOGIN_TIMEOUT', devices: 'ERR_UU_SERVICE_UNREACHABLE' };
const CANCEL_GRACE_MS = 2_000;
const REFRESH_LIMIT_MS = 1_000;
// 连接层失败可能由外层 UU 会话造成；证书、认证和目标返回的错误与它无关。读响应正文时的
// 中断只以 ERR_INCOMPLETE_RESPONSE 上报。
const CONNECTION_CODES = new Set([
  'ECONNRESET', 'ECONNREFUSED', 'EPIPE', 'ETIMEDOUT', 'ERR_TUNNEL_CLOSED', 'ERR_INCOMPLETE_RESPONSE',
]);
const TEMPORARY = new Set([
  'CONNECTING', 'SERVICE_UNREACHABLE', 'SERVICE_REJECTED', 'DEVICE_OFFLINE', 'DEVICE_UNAVAILABLE',
  'NEGOTIATION_FAILED', 'SESSION_LOST', 'TARGET_REFUSED', 'TARGET_TIMEOUT', 'TARGET_BUSY', 'TARGET_FAILED',
].map((name) => `ERR_UU_${name}`));
const ROUTE_LABEL = { p2p: 'P2P', relay: 'TURN 中继' };
const CHANNEL_STAGES = new Set([
  'joining', 'room', 'tool_granted', 'offer', 'answer', 'ice', 'dtls', 'sctp', 'opening_channels', 'ready',
]);
const TARGET_STATES = new Set(['unknown', 'accepted', 'refused', 'timeout', 'busy', 'failed']);
const MAPPING_FAILURES = new Set([
  'waiting_timeout', 'ack_timeout', 'remote_timeout', 'remote_rejected', 'malformed', 'unexpected_reply',
  'cancelled', 'local_busy', 'stream_failure',
]);

// 控制快照也是诊断报告的来源。只转交分类和计数，不转发原始控制消息、流标识或错误文本。
function mappingStatus({ session, target_state: target, channels, streams }) {
  const count = n => Number.isSafeInteger(n) && n >= 0 ? n : undefined;
  const flag = b => typeof b === 'boolean' ? b : undefined;
  const failure = value => MAPPING_FAILURES.has(value) ? value : undefined;
  const m = streams.mapping;
  const targetState = session === 'connected' && TARGET_STATES.has(target) ? target : undefined;
  return {
    targetState,
    // 连接中断或新请求已成功时，不能用累计的最近失败解释当前会话。
    targetFailure: targetState && targetState !== 'accepted' && targetState !== 'unknown'
      ? failure(m?.last_target_failure) : undefined,
    channels: channels ? {
      stage: CHANNEL_STAGES.has(channels.stage) ? channels.stage : undefined,
      controlAck: flag(channels.control_ack), fileAck: flag(channels.file_ack),
      controlReceived: flag(channels.control_received), toolStatus: flag(channels.tool_status),
      synWritten: count(channels.syn_written), ackReceived: count(channels.ack_received),
      ignored: count(channels.ignored), invalid: count(channels.invalid),
    } : undefined,
    mapping: m ? {
      synQueued: count(m.syn_queued), ackMatched: count(m.ack_matched), ackRejected: count(m.ack_rejected),
      remoteTimeouts: count(m.remote_timeouts), ackUnmatched: count(m.ack_unmatched), malformed: count(m.malformed),
      waitingTimeouts: count(m.waiting_timeouts), ackTimeouts: count(m.ack_timeouts), cancelled: count(m.cancelled),
      firstFailure: failure(m.first_failure), lastFailure: failure(m.last_failure),
      active: count(streams.active), opened: count(streams.opened), failed: count(streams.failed),
      bytesSent: count(streams.bytes_sent), bytesReceived: count(streams.bytes_received),
    } : undefined,
  };
}

function failure(code, message, field) {
  return Object.assign(new Error(message), { code, field });
}

function uuCode(name) {
  return `ERR_UU_${name.toUpperCase()}`;
}

/**
 * 启动内置组件，逐条交出它的事件。系统拒绝启动和进程退出都只以一次 onClose 结束。
 * 环境只保留查找程序和字符集所需的变量，组件得不到隧道凭据。
 */
function startHelper({ helper, stateDir }, args, stderr, onEvent, onClose) {
  let child;
  try {
    child = spawn(helper, ['--json', '--state-dir', stateDir, ...args], {
      env: { PATH: process.env.PATH, LANG: process.env.LANG }, stdio: ['pipe', 'pipe', stderr],
    });
  } catch (err) {
    // 架构不符等错误由 spawn 同步抛出，不会触发 error 或 close。
    queueMicrotask(() => onClose(err));
    return null;
  }
  let error;
  child.on('error', (err) => { error = err; });
  child.stdin.on('error', () => {});
  createInterface({ input: child.stdout, crlfDelay: Infinity }).on('line', (line) => {
    let event;
    try {
      event = JSON.parse(line);
    } catch {
      return; // 进程被强制结束时，最后一行可能不完整。
    }
    onEvent(event);
  });
  child.once('close', () => onClose(error));
  return child;
}

/** 执行一次登录、设备列表或退出登录。登录事件里的二维码只交给调用方，不写入任何文件。 */
function runCommand({ helper, stateDir, command, signal, onEvent }) {
  return new Promise((resolve, reject) => {
    let last;
    let deadline;
    let overdue = false;
    const child = startHelper({ helper, stateDir }, [command], 'ignore', (event) => {
      if (event.event === 'result' || event.event === 'error') last = event;
      else onEvent?.(event);
    }, (error) => {
      clearTimeout(deadline);
      signal?.removeEventListener('abort', abort);
      if (signal?.aborted) reject(failure('ABORT_ERR', '操作已取消'));
      else if (last?.event === 'result') resolve(last.data);
      else if (last) reject(failure(uuCode(last.code), last.message));
      else if (overdue && OVERDUE[command]) reject(failure(OVERDUE[command], '内置 UU 组件没有按时应答'));
      else reject(failure('ERR_UU_HELPER', error ? '无法启动内置 UU 组件' : '内置 UU 组件没有应答'));
    });
    // 组件退出前不回报取消，否则紧接着的下一次登录会遇到仍被占用的登录锁。
    const abort = () => {
      child?.stdin.end();
      clearTimeout(deadline);
      deadline = setTimeout(() => child?.kill('SIGKILL'), CANCEL_GRACE_MS);
    };
    if (signal?.aborted) abort();
    else {
      signal?.addEventListener('abort', abort, { once: true });
      deadline = setTimeout(() => {
        overdue = true;
        child?.kill('SIGKILL');
      }, COMMAND_LIMIT_MS[command]);
    }
  });
}

/** 组件能否在本机运行，并使用双方约定的接口。 */
async function checkHelper({ helper, stateDir }) {
  let version;
  try {
    version = await runCommand({ helper, stateDir, command: 'version' });
  } catch {
    throw failure('ERR_UU_HELPER', '内置 UU 组件无法运行，请重新安装应用。');
  }
  if (version.name !== 'uu-client' || version.control !== CONTROL) {
    throw Object.assign(failure('ERR_PROJECT', '内置 UU 组件与 TwinFerry 不配套，请重新安装应用。', 'projectPath'),
      { capability: 'uu' });
  }
}

/**
 * 一次常驻的 UU 传输。本地端点在进程存活期间不变，会话断开由组件自己恢复；进程
 * 退出由监管者处理。标准输入关闭即要求它退出，监管者被强制结束时同样成立。
 */
class UUTransport {
  constructor({ helper, stateDir, deviceID, target, listenPort }, { onReady, onChange, onExit }) {
    this.asked = 0;
    this.waiting = [];
    this.state = undefined;
    let fault;
    this.child = startHelper(
      { helper, stateDir },
      ['run', '--device', deviceID, '--target', target, '--avoid-port', String(listenPort)], 'inherit',
      ({ event, state, asked, code }) => {
        if (event === 'error') fault = uuCode(code);
        if (event !== 'state') return;
        const previous = this.state;
        this.state = state;
        this.settle(asked);
        if (!previous) onReady();
        onChange(previous, state);
      },
      (error) => {
        this.child = null;
        this.settle(Infinity);
        onExit(fault ?? 'ERR_UU_HELPER', error);
      },
    );
  }

  /** 客户端的拨号参数。端口由系统在组件启动时分配。 */
  get endpoint() {
    return ['--server', this.state.listen];
  }

  settle(asked) {
    this.waiting = this.waiting.filter(({ number, done }) => {
      if (number > asked) return true;
      done();
      return false;
    });
  }

  /** 组件复位一条连接时已更新状态，但那一行可能还在管道里。索取一份不早于此刻的状态。 */
  refresh() {
    return new Promise((resolve) => {
      if (!this.child) return resolve();
      const number = ++this.asked;
      const timer = setTimeout(() => {
        this.waiting = this.waiting.filter((item) => item.number !== number);
        resolve();
      }, REFRESH_LIMIT_MS);
      this.waiting.push({ number, done: () => { clearTimeout(timer); resolve(); } });
      this.child.stdin.write('\n');
    });
  }

  /** 会话或目标不可用时返回其错误码；外层正常时返回 undefined。 */
  problem() {
    if (!this.child || !this.state) return 'ERR_UU_HELPER';
    const { session, identity, error, target_state: target } = this.state;
    if (session !== 'connected') {
      return identity === 'expired' ? 'ERR_UU_LOGIN_EXPIRED' : uuCode(error?.code ?? 'connecting');
    }
    if (target === 'unknown' || target === 'accepted') return undefined;
    return TARGET_STATES.has(target) ? uuCode(`target_${target}`) : 'ERR_UU_TARGET_FAILED';
  }

  /** 把由外层造成的连接失败归到 UU 阶段。其余失败原样返回，包括还没有拨向组件的本机接入阶段。 */
  async explain(report) {
    if (report.stage === 'LOCAL' || !CONNECTION_CODES.has(report.code)) return report;
    if (!this.problem()) await this.refresh();
    const code = this.problem();
    // 目标状态只能解释尚未建立的内层连接。
    if (!code || (code.startsWith('ERR_UU_TARGET_') && report.stage !== 'TCP/TLS')) return report;
    return { ...report, stage: 'UU', code, ...('retryable' in report && { retryable: TEMPORARY.has(code) }) };
  }

  snapshot() {
    if (!this.state) return undefined;
    const { state } = this;
    return {
      session: state.session, identity: state.identity, generation: state.generation, route: state.route,
      deviceOnline: state.device_online ?? undefined, problem: this.problem(),
      retryAt: state.retry_at ? new Date(state.retry_at).toISOString() : undefined,
      connections: state.streams.active + state.streams.connecting + state.streams.draining,
      ...mappingStatus(state),
      version: state.version,
    };
  }

  stop() {
    this.child?.stdin.end();
    this.child?.kill('SIGTERM');
  }

  kill() {
    this.child?.kill('SIGKILL');
  }
}

/** 两次状态之间值得留下的一条事件。计数和重试时间的变化不算。 */
function transportEvent(previous, state) {
  const connected = state.session === 'connected';
  if (connected && previous?.generation !== state.generation) {
    return { level: 'INFO', kind: 'uu.connected', message: `UU 会话已建立（${ROUTE_LABEL[state.route] ?? '路径未知'}）` };
  }
  if (connected && previous.route !== state.route) {
    return { level: 'INFO', kind: 'uu.route', message: `UU 路径已变为 ${ROUTE_LABEL[state.route] ?? '未知'}` };
  }
  const name = state.error?.code;
  if (connected || !name || (previous?.error?.code === name && previous.session === state.session)) return undefined;
  const code = state.identity === 'expired' ? 'ERR_UU_LOGIN_EXPIRED' : uuCode(name);
  if (previous?.session === 'connected') return { level: 'WARN', kind: 'uu.lost', code, message: 'UU 会话已中断' };
  return { level: 'WARN', kind: 'uu.unavailable', code, message: '尚未建立 UU 会话' };
}

module.exports = { UUTransport, transportEvent, runCommand, checkHelper };
