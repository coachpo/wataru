'use strict';

const { execFileSync } = require('node:child_process');
const { readFileSync, readdirSync } = require('node:fs');
const hz = Number(execFileSync('getconf', ['CLK_TCK']));

function resources(pid) {
  const proc = `/proc/${pid}`;
  const stats = readFileSync(proc + '/stat', 'utf8').split(' ');
  const status = readFileSync(proc + '/status', 'utf8');
  return {
    cpuMs: (Number(stats[13]) + Number(stats[14])) * 1000 / hz,
    fd: readdirSync(proc + '/fd').length,
    rssKiB: Number(status.match(/VmRSS:\s+(\d+)/)[1]),
    peakKiB: Number(status.match(/VmHWM:\s+(\d+)/)[1]),
  };
}

function latency(times) {
  const sorted = times.toSorted((a, b) => a - b);
  return [0.5, 0.95].map((p) => Math.round(sorted[Math.ceil(sorted.length * p) - 1] * 1000));
}

module.exports = { latency, resources };
