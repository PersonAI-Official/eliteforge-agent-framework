import fs from 'node:fs';
import path from 'node:path';
import { buildProject, checkProject, run, backendKind } from './pack.mjs';

const root = process.cwd();
const command = process.argv[2];
const readBackendKind = () => backendKind(JSON.parse(fs.readFileSync(path.join(root, 'manifest.json'), 'utf8')));
const rustCrateDir = () => {
  const kind = readBackendKind();
  if (kind === 'native') return path.join(root, 'native');
  if (kind === 'wasm' && fs.existsSync(path.join(root, 'wasm-src/Cargo.toml'))) return path.join(root, 'wasm-src');
  return null;
};

try {
  if (Number(process.versions.node.split('.')[0]) < 22) throw new Error('需要 Node.js >= 22');
  const version = process.env.CAP_VERSION ?? '';
  const crate = rustCrateDir();
  switch (command) {
    case 'help':
      console.log('make help/doctor/install/clean/format/lint/build/dev/deploy\ndoctor 检查环境；install 拉取 Rust 依赖；lint 静态及编译检查；build 生成 ZIP；format 格式化 Rust；clean 清理构建产物。\n支持 native（native/）、wasm（wasm-src/ 或预编译 .wasm）、declarative（无 backend）。\nVERSION 留空或与 manifest.json 相同。');
      break;
    case 'doctor': {
      checkProject(root);
      run('node', ['--version'], root);
      if (crate) {
        run('cargo', ['--version'], root);
        run('rustc', ['--version'], root);
      }
      console.log('警告：尚未配置远程制品发布；模板静态校验通过。');
      break;
    }
    case 'install':
      if (crate) {
        if (!fs.existsSync(path.join(crate, 'Cargo.lock'))) run('cargo', ['generate-lockfile'], crate);
        run('cargo', ['fetch', '--locked'], crate);
      } else console.log('当前 backend 不需要安装 Rust 依赖。');
      break;
    case 'format':
      if (crate) run('cargo', ['fmt'], crate);
      else console.log('当前 backend 没有需要格式化的 Rust 代码。');
      break;
    case 'lint':
      checkProject(root);
      for (const script of ['pack.mjs', 'archive.mjs', 'project.mjs']) run('node', ['--check', `scripts/${script}`], root);
      if (crate) {
        run('cargo', ['fmt', '--', '--check'], crate);
        if (!fs.existsSync(path.join(crate, 'Cargo.lock'))) throw new Error('请先执行 make install 生成并保留 Cargo.lock');
        const args = readBackendKind() === 'wasm' ? ['check', '--locked', '--target', 'wasm32-wasip2'] : ['check', '--locked'];
        run('cargo', args, crate);
      }
      break;
    case 'build': buildProject(root, version); break;
    case 'clean':
      if (crate) run('cargo', ['clean'], crate);
      fs.rmSync(path.join(root, 'output'), { recursive: true, force: true });
      break;
    case 'dev': throw new Error('本模板没有常驻开发服务，请构建后导入 Tron 调试');
    case 'deploy': throw new Error('尚未配置发布仓库，请按用户指示通过 Tron 能力中心发布 ZIP');
    default: throw new Error('未知命令，请执行 make help');
  }
} catch (error) { console.error(`错误：${error.message}`); process.exitCode = 1; }
