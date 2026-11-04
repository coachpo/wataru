'use strict';

/**
 * 加密隧道：X25519 临时密钥交换 + PSK（口令）绑定 + ChaCha20-Poly1305 记录层。
 *
 * server.js 与 client.js 共用本模块，协议只有这一份实现。
 *
 * 握手的版本、公钥和服务器确认 MAC，以及记录头可见；应用字节和结束消息经 AEAD 认证。
 *
 * 密钥派生（两端一致）：
 *   psk  = scrypt(口令, 固定盐)                                   启动时算一次
 *   ss   = X25519(本端临时私钥, 对端临时公钥)                      每条连接一次
 *   okm  = HKDF-SHA256(ikm=ss, salt=psk, info="simple-tunnel/v1"‖e_c‖e_s)
 *   k_c2s/k_s2c = okm[0:32]/okm[32:64]，nonce 前缀 = okm[64:68]/okm[68:72]
 *
 * 把 psk 作为 HKDF 的 salt 意味着：不知道口令的一方既解不开密文，也无法完成握手
 * （口令不同 → 派生出的密钥不同 → 确认值与记录校验都失败）。握手里的服务器确认值
 * 提供服务器认证；客户端认证由第一条记录完成——目标请求头用 k_c2s 加密，服务器能解开
 * 就说明客户端掌握口令。因此口令同时提供双向认证与访问控制，不需要额外分发证书。
 *
 * 记录层：| type(1) | len(2,=明文长度+16) | 密文 | tag(16) |，AAD 为前三字节；
 * nonce = 4 字节方向前缀 ‖ 8 字节单调计数器，计数器不重用即不会
 * 出现 (key, nonce) 重复。
 */

const crypto = require('node:crypto');
const { Duplex } = require('node:stream');
const net = require('node:net');
const { SocketReader, ipv6ToString } = require('./util.js');

// 结束必须由认证记录证明；不接受仅凭 TCP FIN 结束的旧版本。
const VERSION = 0x03;
const PUBLIC_KEY_LENGTH = 32;
const CONFIRM_LENGTH = 32;
const CIPHER = 'chacha20-poly1305';
const TAG_LENGTH = 16;

// 地址类型：与 SOCKS5（RFC 1928 §5）一致，隧道内的目标请求头复用同一套编码。
const ATYP_IPV4 = 0x01;
const ATYP_DOMAIN = 0x03;
const ATYP_IPV6 = 0x04;

// 隧道内应答状态码：取值与 SOCKS5 REP（RFC 1928 §6）一致，
// 客户端因此可以把服务器返回的状态码原样回给本地应用。
const STATUS = {
  OK: 0x00,
  GENERAL_FAILURE: 0x01,
  NOT_ALLOWED: 0x02,
  NETWORK_UNREACHABLE: 0x03,
  HOST_UNREACHABLE: 0x04,
  CONNECTION_REFUSED: 0x05,
  TTL_EXPIRED: 0x06,
  COMMAND_NOT_SUPPORTED: 0x07,
  ADDRESS_TYPE_NOT_SUPPORTED: 0x08,
};

const STATUS_LABEL = {
  [STATUS.OK]: '成功',
  [STATUS.GENERAL_FAILURE]: '常规失败',
  [STATUS.NOT_ALLOWED]: '规则不允许',
  [STATUS.NETWORK_UNREACHABLE]: '网络不可达',
  [STATUS.HOST_UNREACHABLE]: '主机不可达',
  [STATUS.CONNECTION_REFUSED]: '连接被拒绝',
  [STATUS.TTL_EXPIRED]: 'TTL 超时',
  [STATUS.COMMAND_NOT_SUPPORTED]: '命令不支持',
  [STATUS.ADDRESS_TYPE_NOT_SUPPORTED]: '地址类型不支持',
};

// 每个方向在 TCP FIN 之前发送空载荷 FIN 记录，防止截断被误认为正常结束。
const FRAME_DATA = 0x00;
const FRAME_FIN = 0x01;
const FRAME_HEADER_LENGTH = 3;
const MAX_PAYLOAD_LENGTH = 16 * 1024;

// 单方向记录数上限：不做 rekey 的兜底（正常连接一辈子也到不了 2^48 条 16KiB 记录）。
const MAX_RECORDS = 2 ** 48;

// 解密后尚未被消费的明文高/低水位：限制密文在内存里的驻留量。
const PLAIN_HIGH_WATER = 256 * 1024;
const PLAIN_LOW_WATER = 64 * 1024;

// scrypt 参数：一次口令派生约 50ms、32MB，只在进程启动时算一次。
const SCRYPT = { N: 1 << 15, r: 8, p: 1, maxmem: 128 * (1 << 15) * 8 * 2 };
const PSK_SALT = Buffer.from('simple-tunnel/psk/v1', 'utf8');
const INFO_PREFIX = Buffer.from('simple-tunnel/v1', 'utf8');
const LABEL_SERVER_CONFIRM = Buffer.from('server-confirm', 'utf8');

const CONNECT_ERROR_STATUS = {
  ECONNREFUSED: STATUS.CONNECTION_REFUSED,
  ENETUNREACH: STATUS.NETWORK_UNREACHABLE,
  ENETDOWN: STATUS.NETWORK_UNREACHABLE,
  EHOSTUNREACH: STATUS.HOST_UNREACHABLE,
  ENOTFOUND: STATUS.HOST_UNREACHABLE,
  EAI_AGAIN: STATUS.HOST_UNREACHABLE,
  EAI_FAIL: STATUS.HOST_UNREACHABLE,
  ETIMEDOUT: STATUS.TTL_EXPIRED,
  EACCES: STATUS.NOT_ALLOWED,
  EPERM: STATUS.NOT_ALLOWED,
};

class ConnectError extends Error {
  constructor(status, message) {
    super(message);
    this.name = 'ConnectError';
    this.status = status;
  }
}

/** 把连接失败的 errno 映射成状态码，附上便于定位的说明文本。 */
function mapConnectError(err, target) {
  const code = err && err.code;
  const status = CONNECT_ERROR_STATUS[code] ?? STATUS.GENERAL_FAILURE;
  return new ConnectError(status, `${target} ${code || (err && err.message) || '连接失败'}`);
}

// ---------------------------------------------------------------------------
// 密钥派生
// ---------------------------------------------------------------------------

function derivePsk(password) {
  return crypto.scryptSync(Buffer.from(String(password), 'utf8'), PSK_SALT, 32, SCRYPT);
}

/** 口令指纹：只用于两端对比排查“口令不一致”，不含口令本身。 */
function pskFingerprint(psk) {
  return crypto.createHash('sha256').update(psk).digest('hex').slice(0, 8);
}

function x25519Generate() {
  const { privateKey, publicKey } = crypto.generateKeyPairSync('x25519');
  const jwk = publicKey.export({ format: 'jwk' });
  return { privateKey, publicRaw: Buffer.from(jwk.x, 'base64url') };
}

function x25519Shared(privateKey, peerRaw) {
  const publicKey = crypto.createPublicKey({
    key: { kty: 'OKP', crv: 'X25519', x: peerRaw.toString('base64url') },
    format: 'jwk',
  });
  const shared = crypto.diffieHellman({ privateKey, publicKey });
  // 小阶公钥会让共享密钥退化成全零，此时密钥只由口令决定，直接拒绝。
  if (shared.every((byte) => byte === 0)) throw new Error('对端公钥非法（共享密钥为全零）');
  return shared;
}

function deriveKeys(shared, psk, transcript) {
  const okm = Buffer.from(
    crypto.hkdfSync('sha256', shared, psk, Buffer.concat([INFO_PREFIX, transcript]), 32 * 2 + 4 * 2),
  );
  return {
    c2s: { key: okm.subarray(0, 32), prefix: okm.subarray(64, 68) },
    s2c: { key: okm.subarray(32, 64), prefix: okm.subarray(68, 72) },
  };
}

function confirmTag(key, label, transcript) {
  return crypto.createHmac('sha256', key).update(label).update(transcript).digest();
}

function equalConstantTime(a, b) {
  return a.length === b.length && crypto.timingSafeEqual(a, b);
}

function makeNonce(prefix, counter) {
  const nonce = Buffer.alloc(12);
  prefix.copy(nonce, 0);
  nonce.writeBigUInt64BE(BigInt(counter), 4);
  return nonce;
}

// ---------------------------------------------------------------------------
// 目标请求头（与 SOCKS5 请求的地址编码一致）
// ---------------------------------------------------------------------------

/** 把 IPv6 文本地址展开成 8 个 16 位分组；不合法直接报错，绝不静默解成另一个地址。 */
function parseIpv6Text(host) {
  const halves = host.split('::');
  if (halves.length > 2) throw new Error(`无法编码的 IPv6 地址: ${host}`);

  const parseHalf = (text) =>
    text === ''
      ? []
      : text.split(':').map((part) => {
          // 只接受 1-4 位十六进制：不认 ::ffff:192.0.2.1 这类内嵌点分写法，避免 parseInt 静默给出错值。
          if (!/^[0-9a-fA-F]{1,4}$/.test(part)) throw new Error(`无法编码的 IPv6 地址: ${host}`);
          return Number.parseInt(part, 16);
        });

  const head = parseHalf(halves[0] ?? '');
  const tail = parseHalf(halves[1] ?? '');
  const missing = 8 - head.length - tail.length;
  // 没有“::”时必须刚好 8 组；有“::”时它至少要压缩掉一组。
  if (halves.length === 1 ? missing !== 0 : missing < 1) throw new Error(`无法编码的 IPv6 地址: ${host}`);
  return [...head, ...Array.from({ length: missing }, () => 0), ...tail];
}

/** 编码目标地址：IP 字面量用 ATYP_IPV4/ATYP_IPV6，其余当域名。 */
function encodeTarget(host, port) {
  const portBytes = Buffer.alloc(2);
  portBytes.writeUInt16BE(port);

  if (net.isIPv4(host)) {
    return Buffer.concat([Buffer.from([ATYP_IPV4]), Buffer.from(host.split('.').map(Number)), portBytes]);
  }
  if (net.isIPv6(host)) {
    const bytes = Buffer.alloc(16);
    parseIpv6Text(host).forEach((value, index) => bytes.writeUInt16BE(value, index * 2));
    return Buffer.concat([Buffer.from([ATYP_IPV6]), bytes, portBytes]);
  }

  const name = Buffer.from(host, 'utf8');
  if (name.length === 0 || name.length > 255) throw new Error(`无法编码的目标域名: ${host}`);
  return Buffer.concat([Buffer.from([ATYP_DOMAIN, name.length]), name, portBytes]);
}

// ---------------------------------------------------------------------------
// 隧道 socket
// ---------------------------------------------------------------------------

/**
 * 加密隧道，对上层是一个 Duplex：
 *   写 → 切成数据帧加密发给对端；认证 FIN 与 TCP FIN 都到达后 → 可读侧 end。
 * 两端都允许半关闭：write 侧 end() 发认证 FIN 后半关闭 TCP 写侧，读侧仍可继续收数据。
 *
 * 握手刚结束时隧道里通常已经有解密好的字节（目标请求头、应答状态码），调用方用
 * readExactly() 精确取走；取剩的字节留在内部队列，之后 pipe/read 会按序拿到，不会丢也不会重排。
 * 精确读取与流式读取不能混用：一旦有人开始读取流（pipe/data/_read），readExactly 会拒绝。
 */
class TunnelSocket extends Duplex {
  constructor(raw, keys, role, initial) {
    super({ allowHalfOpen: true });
    const sending = role === 'client' ? keys.c2s : keys.s2c;
    const receiving = role === 'client' ? keys.s2c : keys.c2s;

    // 常驻 error 监听（与两端 socket 的处理一致）：握手完成到 relay() 接管之间有一段时间，
    // 期间底层 RST 之类的隧道级错误若无人接管，会变成未捕获的 'error' 事件并杀掉进程。
    // 上层照样能通过 readExactly/pipe 拿到失败，不会被这条监听吞掉。
    this.on('error', () => {});

    this.raw = raw;
    this.sendKey = sending.key;
    this.sendPrefix = sending.prefix;
    this.recvKey = receiving.key;
    this.recvPrefix = receiving.prefix;
    this.sendCounter = 0;
    this.recvCounter = 0;

    this.cipher = Buffer.alloc(0); // 已到达但尚未解密的密文
    this.plainChunks = []; // 已解密、尚未被消费的明文
    this.plainLength = 0;
    this.exactWaiters = [];
    this.flowStarted = false; // 是否已进入流式读取（之后不允许精确读取）
    this.authenticatedEnd = false;
    this.remoteEnded = false;
    this.readEnded = false;
    this.rawPaused = false;
    this.failure = null;
    this.cancelWrite = null;

    this.onRawData = (chunk) => {
      try {
        this.feed(chunk);
      } catch (err) {
        this.destroy(err);
      }
    };
    this.onRawEnd = () => {
      if (this.cipher.length > 0 || !this.authenticatedEnd) {
        this.destroy(new Error('隧道被截断：TCP 结束前缺少完整认证结束记录'));
        return;
      }
      this.remoteEnded = true;
      this.settleExact();
      this.pump();
    };
    this.onRawClose = () => {
      if (!this.destroyed && (!this.remoteEnded || !raw.writableFinished)) {
        this.destroy(new Error('隧道连接在认证关闭完成前关闭'));
      }
      // 正常 TCP close 时上层可能仍未消费完明文，交给 Duplex 排空后自动销毁。
    };
    this.onRawError = (err) => this.destroy(err);

    raw.on('data', this.onRawData);
    raw.on('end', this.onRawEnd);
    raw.on('close', this.onRawClose);
    raw.on('error', this.onRawError);
    // 握手用的是 'data' 监听（流动模式），这里继续流动，避免中间出现无人接管的窗口。
    raw.resume();

    if (initial && initial.length > 0) this.feed(initial);
  }

  /** 精确读取 n 字节解密后的明文；取剩的字节留在内部队列，之后 pipe 仍按序拿到。 */
  readExactly(n) {
    if (this.flowStarted) {
      return Promise.reject(new Error('隧道已进入流式读取，不能再精确读取'));
    }
    if (n <= 0) return Promise.resolve(Buffer.alloc(0));
    return new Promise((resolve, reject) => {
      this.exactWaiters.push({ n, resolve, reject });
      this.settleExact();
    });
  }

  /** 读取目标请求头（服务器侧）：| atyp | addr | port(2) |。 */
  async readTarget() {
    const [addressType] = await this.readExactly(1);

    let host;
    if (addressType === ATYP_IPV4) {
      host = Array.from(await this.readExactly(4)).join('.');
    } else if (addressType === ATYP_IPV6) {
      host = ipv6ToString(await this.readExactly(16));
    } else if (addressType === ATYP_DOMAIN) {
      const [nameLength] = await this.readExactly(1);
      if (nameLength === 0) throw new Error('目标域名为空');
      const nameBytes = await this.readExactly(nameLength);
      host = nameBytes.toString('utf8');
    } else {
      throw new ConnectError(STATUS.ADDRESS_TYPE_NOT_SUPPORTED, `不支持的目标地址类型 0x${addressType.toString(16)}`);
    }

    const portBytes = await this.readExactly(2);
    const port = portBytes.readUInt16BE(0);
    if (port === 0) throw new ConnectError(STATUS.GENERAL_FAILURE, '目标端口为 0');
    return { host, port };
  }

  takePlain(n) {
    const parts = [];
    let need = n;
    while (need > 0) {
      const chunk = this.plainChunks[0];
      if (chunk.length <= need) {
        this.plainChunks.shift();
        this.plainLength -= chunk.length;
        parts.push(chunk);
        need -= chunk.length;
      } else {
        parts.push(chunk.subarray(0, need));
        this.plainChunks[0] = chunk.subarray(need);
        this.plainLength -= need;
        need = 0;
      }
    }
    return parts.length === 1 ? parts[0] : Buffer.concat(parts, n);
  }

  settleExact() {
    while (this.exactWaiters.length > 0) {
      const waiter = this.exactWaiters[0];
      if (this.plainLength >= waiter.n) {
        this.exactWaiters.shift();
        waiter.resolve(this.takePlain(waiter.n));
        continue;
      }
      if (this.failure || this.remoteEnded) {
        this.exactWaiters.shift();
        waiter.reject(this.failure ?? new Error('隧道在读取完成前关闭'));
        continue;
      }
      return;
    }
  }

  feed(chunk) {
    if (this.authenticatedEnd && chunk.length > 0) throw new Error('认证结束记录之后仍有数据');
    this.cipher = this.cipher.length === 0 ? chunk : Buffer.concat([this.cipher, chunk]);

    let offset = 0;
    while (this.cipher.length - offset >= FRAME_HEADER_LENGTH) {
      const type = this.cipher[offset];
      const length = this.cipher.readUInt16BE(offset + 1);
      if (length < TAG_LENGTH || length > MAX_PAYLOAD_LENGTH + TAG_LENGTH) {
        throw new Error(`隧道帧长度非法: ${length}`);
      }
      if (this.cipher.length - offset < FRAME_HEADER_LENGTH + length) break;

      const frame = this.cipher.subarray(offset, offset + FRAME_HEADER_LENGTH + length);
      offset += FRAME_HEADER_LENGTH + length;
      this.decryptFrame(type, frame);
      if (this.destroyed) break;
    }

    if (offset > 0) this.cipher = Buffer.from(this.cipher.subarray(offset));
    if (this.authenticatedEnd && this.cipher.length > 0) throw new Error('认证结束记录之后仍有数据');
    if (!this.destroyed && this.plainLength > PLAIN_HIGH_WATER) this.pauseRaw();
  }

  decryptFrame(type, frame) {
    if (this.authenticatedEnd) throw new Error('认证结束记录之后仍有数据');
    if (this.recvCounter >= MAX_RECORDS) throw new Error('隧道记录数超过上限');

    const length = frame.readUInt16BE(1);
    const body = frame.subarray(FRAME_HEADER_LENGTH, FRAME_HEADER_LENGTH + length - TAG_LENGTH);
    const tag = frame.subarray(FRAME_HEADER_LENGTH + length - TAG_LENGTH, FRAME_HEADER_LENGTH + length);

    const decipher = crypto.createDecipheriv(CIPHER, this.recvKey, makeNonce(this.recvPrefix, this.recvCounter), {
      authTagLength: TAG_LENGTH,
    });
    this.recvCounter += 1;
    decipher.setAAD(frame.subarray(0, FRAME_HEADER_LENGTH));
    decipher.setAuthTag(tag);

    let plain;
    try {
      plain = Buffer.concat([decipher.update(body), decipher.final()]);
    } catch {
      throw new Error('隧道帧校验失败：口令不一致或数据被篡改');
    }

    if (type === FRAME_FIN) {
      if (plain.length !== 0) throw new Error('认证结束记录的载荷必须为空');
      this.authenticatedEnd = true;
      return;
    }
    if (type !== FRAME_DATA) throw new Error(`未知帧类型 0x${type.toString(16)}`);

    if (plain.length > 0) {
      this.plainChunks.push(plain);
      this.plainLength += plain.length;
    }
    this.settleExact();
    this.pump();
  }

  encryptFrame(type, payload) {
    if (this.sendCounter >= MAX_RECORDS) throw new Error('隧道记录数超过上限');
    const length = payload.length + TAG_LENGTH;
    const header = Buffer.from([type, length >> 8, length & 0xff]);
    const cipher = crypto.createCipheriv(CIPHER, this.sendKey, makeNonce(this.sendPrefix, this.sendCounter), {
      authTagLength: TAG_LENGTH,
    });
    this.sendCounter += 1;
    cipher.setAAD(header);
    const body = Buffer.concat([cipher.update(payload), cipher.final()]);
    return Buffer.concat([header, body, cipher.getAuthTag()]);
  }

  pauseRaw() {
    if (this.rawPaused) return;
    this.rawPaused = true;
    this.raw.pause();
  }

  resumeRaw() {
    if (!this.rawPaused) return;
    this.rawPaused = false;
    this.raw.resume();
  }

  pump() {
    if (!this.flowStarted || this.readEnded) return;
    while (this.plainChunks.length > 0) {
      const chunk = this.plainChunks.shift();
      this.plainLength -= chunk.length;
      if (!this.push(chunk)) {
        this.pauseRaw();
        return;
      }
    }
    // 明文已降到低水位就立刻恢复底层读取：不能只指望 _read()。
    // _read() 可能在 plainLength 还高的时候就被调用过一次（当时跳过恢复），
    // 之后又没有新数据来触发它，就会永久停在 paused 状态（写侧虽已写满却无法 drain）。
    if (this.rawPaused && this.plainLength <= PLAIN_LOW_WATER) this.resumeRaw();
    if (this.plainChunks.length === 0 && this.remoteEnded) {
      this.readEnded = true;
      this.push(null);
    }
  }

  _read() {
    if (this.exactWaiters.length > 0) {
      this.destroy(new Error('精确读取未完成时不能同时读取流'));
      return;
    }
    // 第一次被读取即视为进入流式阶段：之后的明文按序 push，不再允许精确读取。
    this.flowStarted = true;
    if (this.rawPaused && this.plainLength <= PLAIN_LOW_WATER && this.readableLength < this.readableHighWaterMark) {
      this.resumeRaw();
    }
    this.pump();
  }

  _write(chunk, encoding, callback) {
    const payload = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk, encoding);

    // 底层写满时保留本次剩余数据；销毁必须同时取消 drain 并完成此写入。
    let offset = 0;
    let completed = false;
    const finish = (err) => {
      if (completed) return;
      completed = true;
      this.raw.off('drain', writeRemainingFrames);
      if (this.cancelWrite === finish) this.cancelWrite = null;
      callback(err);
    };
    const writeRemainingFrames = () => {
      if (completed) return;
      if (this.destroyed || this.raw.destroyed) {
        finish(this.failure ?? new Error('隧道已关闭，无法继续写入'));
        return;
      }
      try {
        while (offset < payload.length) {
          const end = Math.min(offset + MAX_PAYLOAD_LENGTH, payload.length);
          const frame = this.encryptFrame(FRAME_DATA, payload.subarray(offset, end));
          offset = end;
          if (!this.raw.write(frame)) {
            if (!completed) this.raw.once('drain', writeRemainingFrames);
            return;
          }
        }
      } catch (err) {
        finish(err);
        return;
      }
      finish();
    };

    this.cancelWrite = finish;
    writeRemainingFrames();
  }

  _final(callback) {
    if (this.raw.destroyed) {
      callback(new Error('底层连接已关闭，无法发送认证结束记录'));
      return;
    }
    try {
      // socket.end 排空此记录后才发送 TCP FIN；另一方向仍可继续接收。
      this.raw.end(this.encryptFrame(FRAME_FIN, Buffer.alloc(0)), callback);
    } catch (err) {
      callback(err);
    }
  }

  _destroy(err, callback) {
    this.failure = err ?? new Error('隧道已关闭');
    this.settleExact();
    this.raw.off('data', this.onRawData);
    this.raw.off('end', this.onRawEnd);
    this.raw.off('close', this.onRawClose);
    this.raw.off('error', this.onRawError);
    if (!this.raw.destroyed) {
      // 出错时用 RST：明确告诉对端“连接坏了”，否则截断的数据流会伪装成正常结束。
      if (err && typeof this.raw.resetAndDestroy === 'function') this.raw.resetAndDestroy();
      else this.raw.destroy();
    }
    // 完成在途 _write 后，Writable 才能以错误释放排队写入和 end 等待者。
    const cancelWrite = this.cancelWrite;
    this.cancelWrite = null;
    if (cancelWrite !== null) cancelWrite(this.failure);
    callback(err);
  }
}

// ---------------------------------------------------------------------------
// 握手
// ---------------------------------------------------------------------------

function takeLeftover(reader) {
  const chunks = reader.release();
  return chunks.length === 1 ? chunks[0] : Buffer.concat(chunks);
}

/** 服务器侧握手：读客户端临时公钥 → 回自己的公钥与确认值（客户端身份由第一条记录证明）。 */
async function serverHandshake(raw, psk) {
  const reader = new SocketReader(raw);
  try {
    const version = await reader.read(1);
    if (version[0] !== VERSION) throw new Error(`协议版本不支持: 0x${version[0].toString(16)}`);

    const clientPublic = await reader.read(PUBLIC_KEY_LENGTH);
    const ephemeral = x25519Generate();
    const shared = x25519Shared(ephemeral.privateKey, clientPublic);
    const transcript = Buffer.concat([clientPublic, ephemeral.publicRaw]);
    const keys = deriveKeys(shared, psk, transcript);

    const confirm = confirmTag(keys.s2c.key, LABEL_SERVER_CONFIRM, transcript);
    raw.write(Buffer.concat([Buffer.from([VERSION]), ephemeral.publicRaw, confirm]));

    // 不再单独做客户端确认值：客户端身份由接下来的第一条记录证明——目标请求头用
    // k_c2s 加密，口令不同就解不开，readTarget() 会在连接上游之前失败。
    return new TunnelSocket(raw, keys, 'server', takeLeftover(reader));
  } catch (err) {
    reader.release();
    throw err;
  }
}

/** 客户端侧握手：发临时公钥 → 校验服务器确认值（口令不符在这里暴露）。 */
async function clientHandshake(raw, psk) {
  const reader = new SocketReader(raw);
  try {
    const ephemeral = x25519Generate();
    raw.write(Buffer.concat([Buffer.from([VERSION]), ephemeral.publicRaw]));

    const version = await reader.read(1);
    if (version[0] !== VERSION) throw new Error(`协议版本不支持: 0x${version[0].toString(16)}`);

    const serverPublic = await reader.read(PUBLIC_KEY_LENGTH);
    const shared = x25519Shared(ephemeral.privateKey, serverPublic);
    const transcript = Buffer.concat([ephemeral.publicRaw, serverPublic]);
    const keys = deriveKeys(shared, psk, transcript);

    const serverConfirm = await reader.read(CONFIRM_LENGTH);
    if (!equalConstantTime(serverConfirm, confirmTag(keys.s2c.key, LABEL_SERVER_CONFIRM, transcript))) {
      throw new Error('口令不一致或对端不是本协议的服务器');
    }

    return new TunnelSocket(raw, keys, 'client', takeLeftover(reader));
  } catch (err) {
    reader.release();
    throw err;
  }
}

module.exports = {
  STATUS,
  STATUS_LABEL,
  mapConnectError,
  derivePsk,
  pskFingerprint,
  encodeTarget,
  serverHandshake,
  clientHandshake,
};
