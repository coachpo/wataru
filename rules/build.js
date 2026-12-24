'use strict';

const fs = require('node:fs');
const path = require('node:path');
const { installDatabase } = require('../networking/policy');
const { assets, buildRelease, fetchRelease } = require('../networking/policy/source.js');

function localRelease(directory) {
  const metadata = JSON.parse(fs.readFileSync(path.join(directory, 'release.json'), 'utf8'));
  const files = Object.fromEntries(assets.map((name) => [name, fs.readFileSync(path.join(directory, name))]));
  return buildRelease(metadata, files);
}

async function main([output, directory, ...rest]) {
  if (!output || rest.length) throw new Error('用法：node rules/build.js 输出文件 [本地发行数据目录]');
  const data = directory ? localRelease(directory) : await fetchRelease();
  const { version } = installDatabase(output, data);
  console.log(version, output);
}

main(process.argv.slice(2)).catch((error) => {
  console.error(error.message);
  process.exitCode = 1;
});
