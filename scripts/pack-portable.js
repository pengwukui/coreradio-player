// 将 release 主程序打包为免安装版 zip
// 前置:pnpm build:portable(或手动 tauri build --no-bundle --config src-tauri/tauri.portable.conf.json)
const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');

const root = path.resolve(__dirname, '..');
const exe = path.join(root, 'src-tauri', 'target', 'release', 'coreradio-player.exe');

if (!fs.existsSync(exe)) {
  console.error('[pack-portable] 未找到 release 产物,请先运行构建。');
  process.exit(1);
}

const tauriConf = require('../src-tauri/tauri.conf.json');
const outDir = path.join(root, 'dist-portable');
fs.mkdirSync(outDir, { recursive: true });

const zipName = `${tauriConf.productName.replace(/\s+/g, '')}-${tauriConf.version}-win-x64-portable.zip`;
const out = path.join(outDir, zipName);
if (fs.existsSync(out)) fs.rmSync(out);

execFileSync('powershell', [
  '-NoProfile', '-Command',
  `Compress-Archive -LiteralPath '${exe}' -DestinationPath '${out}'`,
]);

const sizeMB = (fs.statSync(out).size / 1024 / 1024).toFixed(2);
console.log(`[pack-portable] 免安装包已生成: ${out} (${sizeMB} MB)`);
console.log('[pack-portable] 解压后直接运行 coreradio-player.exe,数据将存放在 exe 旁的 app-data/ 目录。');
