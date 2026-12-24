'use strict';

const fs = require('node:fs');
const { join } = require('node:path');
const { root } = require('./settings.js');

function target(link) {
  try { return fs.readlinkSync(link); }
  catch (error) {
    if (error.code === 'ENOENT') return;
    if (error.code === 'EINVAL') throw new Error('不是 TwinFerry 管理的链接：' + link);
    throw error;
  }
}

// 两个命令共享一个版本指针。升级或回退只切换此指针，不复制用户状态或覆盖旧软件包。
function linkCommands(action) {
  const local = join(process.env.HOME, '.local');
  const dir = join(local, 'bin');
  const active = join(local, 'opt/twinferry-current');
  const commands = ['twinferry', 'twinferry-server'].map((name) => ({
    link: join(dir, name), to: join(active, 'bin', name),
  }));
  const previous = target(active);
  for (const { link, to } of commands) {
    const current = target(link);
    if (current && current !== to) throw new Error('命令位置已被其他程序占用：' + link);
  }
  if (action === 'uninstall') {
    if (previous !== root) throw new Error('请用当前安装的版本卸载');
    for (const { link, to } of commands) {
      if (target(link) === to) fs.unlinkSync(link);
    }
    fs.unlinkSync(active);
    return { unlinked: root };
  }
  if (previous && !fs.existsSync(join(previous, 'lib/cli.js'))) {
    throw new Error('无法核对原安装，请检查 ' + active);
  }
  fs.mkdirSync(dir, { recursive: true });
  fs.mkdirSync(join(local, 'opt'), { recursive: true });
  const candidate = active + '.' + process.pid;
  fs.symlinkSync(root, candidate);
  try {
    for (const { link, to } of commands) {
      if (!target(link)) fs.symlinkSync(to, link);
    }
    fs.renameSync(candidate, active);
  } catch (error) {
    fs.unlinkSync(candidate);
    throw error;
  }
  return { installed: root, previous, bin: dir };
}

module.exports = { linkCommands };
