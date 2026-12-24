'use strict';

const BOOLEAN_FLAGS = new Set(['help']);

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

module.exports = { parseArgv, parsePort, parseNonNegativeInt, parseTimeout };
