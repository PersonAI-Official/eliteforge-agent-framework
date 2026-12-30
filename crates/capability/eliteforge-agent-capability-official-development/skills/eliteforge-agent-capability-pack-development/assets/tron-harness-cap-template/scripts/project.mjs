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
  if (Number(process.versions.node.split('.')[0]) < 22) throw new Error('Node.js >= 22 is required');
  const version = process.env.CAP_VERSION ?? '';
  const crate = rustCrateDir();
  switch (command) {
    case 'help':
      console.log('make help/doctor/install/clean/format/lint/build/dev/deploy\ndoctor checks environment; install fetches Rust dependencies; lint runs static and compile checks; build produces the ZIP archive; format formats Rust code; clean removes build artifacts.\nSupports native (native/), wasm (wasm-src/ or prebuilt .wasm), and declarative (no backend).\nLeave VERSION empty or match manifest.json.');
      break;
    case 'doctor': {
      checkProject(root);
      run('node', ['--version'], root);
      if (crate) {
        run('cargo', ['--version'], root);
        run('rustc', ['--version'], root);
      }
      console.log('Warning: remote artifact publishing is not configured; template static checks passed.');
      break;
    }
    case 'install':
      if (crate) {
        if (!fs.existsSync(path.join(crate, 'Cargo.lock'))) run('cargo', ['generate-lockfile'], crate);
        run('cargo', ['fetch', '--locked'], crate);
      } else console.log('Current backend does not require Rust dependencies.');
      break;
    case 'format':
      if (crate) run('cargo', ['fmt'], crate);
      else console.log('Current backend has no Rust code to format.');
      break;
    case 'lint':
      checkProject(root);
      for (const script of ['pack.mjs', 'archive.mjs', 'project.mjs']) run('node', ['--check', `scripts/${script}`], root);
      if (crate) {
        run('cargo', ['fmt', '--', '--check'], crate);
        if (!fs.existsSync(path.join(crate, 'Cargo.lock'))) throw new Error('Run make install first to generate and keep Cargo.lock');
        const args = readBackendKind() === 'wasm' ? ['check', '--locked', '--target', 'wasm32-wasip2'] : ['check', '--locked'];
        run('cargo', args, crate);
      }
      break;
    case 'build': buildProject(root, version); break;
    case 'clean':
      if (crate) run('cargo', ['clean'], crate);
      fs.rmSync(path.join(root, 'output'), { recursive: true, force: true });
      break;
    case 'dev': throw new Error('This template has no persistent dev server; build and import into Tron to debug');
    case 'deploy': throw new Error('No publish repository is configured; publish the ZIP through Tron Capability Center as instructed by the user');
    default: throw new Error('Unknown command; run make help');
  }
} catch (error) { console.error(`Error: ${error.message}`); process.exitCode = 1; }
