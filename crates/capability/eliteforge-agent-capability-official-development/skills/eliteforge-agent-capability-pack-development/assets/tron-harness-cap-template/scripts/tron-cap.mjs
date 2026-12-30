#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { checkProject, assertIdentity, assertVersion } from './pack.mjs';

const scripts = path.dirname(fileURLToPath(import.meta.url));
const rootDir = path.resolve(scripts, '..');
const template = path.join(rootDir, 'template');
const runtimeTemplates = path.join(rootDir, 'runtime-templates');
const optionalTemplates = path.join(rootDir, 'optional-templates');

const RUNTIMES = new Set(['native', 'wasm', 'declarative']);

const usage = `Tron 能力包完整模板（对齐 Framework ^1.2.0）
  tron-cap create --id com.example.assistant --name "示例助手" --out ./example-assistant \\
    [--version 0.1.0] [--runtime native|wasm|declarative] [--category productivity] \\
    [--with-agent] [--with-avatars]

运行层：
  native       (默认) Tier 3 原生侧车（native/），构建当前平台 ZIP
  wasm         Tier 2b wasm32-wasip2 沙箱组件（wasm-src/ → wasm/*.wasm），构建 universal ZIP
  declarative  Tier 2a 纯声明包（无 backend，支持 http_tools/mcp/oauth2/skills/surfaces），构建 universal ZIP

可选贡献：
  --with-agent    生成 tron/agents.json 专属内部 Agent（isolatePackCapabilities: true）
  --with-avatars  生成 tron/avatars.json 与 avatars/default.svg 可选智能体头像

预建 skills、ui、tron、mcp、resources、scripts 目录及对应运行层目录；拒绝覆盖已有目录。
需要 Node.js >= 22；native 构建另需 Rust/Cargo，wasm 构建另需 wasm32-wasip2 target。`;

function create(options) {
  const id = options.id;
  const name = options.name ?? id;
  const version = options.version ?? '0.1.0';
  const runtime = options.runtime ?? 'native';
  const category = options.category?.trim() || undefined;
  assertIdentity(id);
  assertVersion(version);
  if (!RUNTIMES.has(runtime)) throw new Error(`不支持的 --runtime：${runtime}（可选 native、wasm、declarative）`);
  if (!options.out) throw new Error('必须指定 --out');
  if (typeof name !== 'string' || !name.trim() || name.length > 120 || /[\x00-\x1f\x7f-\u009f]/.test(name)) {
    throw new Error('名称必须是 1–120 个字符的单行文字');
  }
  if (category !== undefined && !/^[a-z0-9][a-z0-9_-]{0,63}$/.test(category)) {
    throw new Error('category 必须是 1–64 个小写字母、数字、下划线或连字符，且以字母或数字开头');
  }

  // Tron 的专属 Agent 名称上限是 100 个字符；包名称上限是 120。拼接后缀时按
  // Unicode 码点截断，避免生成超过上限的 Agent 名称（代理对也不会被拆开）。
  const agentName = (suffix, limit = 100) => {
    const characters = [...name];
    const suffixCharacters = [...suffix];
    return `${characters.slice(0, Math.max(0, limit - suffixCharacters.length)).join('')}${suffix}`;
  };
  const slug = id.replaceAll('.', '-');
  const crateName = `${slug}-wasm`;
  const toolName = `${id.replaceAll(/[.-]/g, '_')}_echo`;
  const values = {
    PACK_ID: id,
    PACK_SLUG: slug,
    PACK_CRATE: crateName,
    PACK_VERSION: version,
    RUNTIME: runtime,
    TOOL_NAME: toolName,
  };
  // `window.__TRON_UI_RUNTIME__` in the native template is a literal global,
  // not a generator placeholder.
  const literals = new Set(['TRON_UI_RUNTIME']);
  const render = text => text.replace(/__([A-Z_]+)__/g, (match, key) => {
    if (key in values) return values[key];
    if (literals.has(key)) return match;
    throw new Error(`未知模板参数：${match}`);
  });

  const files = new Map();
  function collect(directory, relative = '') {
    for (const entry of fs.readdirSync(directory, { withFileTypes: true })) {
      if (entry.isSymbolicLink()) throw new Error('模板不能包含符号链接');
      const source = path.join(directory, entry.name);
      const target = path.posix.join(relative, render(entry.name).replace(/\.tpl$/, ''));
      if (entry.isDirectory()) collect(source, target);
      else files.set(target, render(fs.readFileSync(source, 'utf8')));
    }
  }
  collect(template);
  if (runtime === 'native') collect(path.join(runtimeTemplates, 'native'), 'native');
  if (runtime === 'wasm') collect(path.join(runtimeTemplates, 'wasm'));

  const withAgent = Boolean(options['with-agent']);
  const withAvatars = Boolean(options['with-avatars']);
  if (withAvatars) collect(path.join(optionalTemplates, 'avatars'), 'avatars');

  for (const file of ['pack.mjs', 'archive.mjs', 'project.mjs']) {
    files.set(`scripts/${file}`, fs.readFileSync(path.join(scripts, file)));
  }

  const json = value => `${JSON.stringify(value, null, 2)}\n`;
  const resources = ['README.md', 'resources/guide.md', 'tron/surfaces.json', 'tron/navigation.json', 'ui/client.js', 'ui/client.css'];
  if (withAgent) resources.push('tron/agents.json');
  if (withAvatars) resources.push('tron/avatars.json', 'avatars/default.svg');
  const wasmModule = `wasm/${slug}.wasm`;
  if (runtime === 'wasm') resources.push(wasmModule);

  const manifest = {
    manifest_version: 1,
    id,
    name,
    description: {
      'zh-CN': `${name} 能力包`,
      en: `${name} capability pack`,
    },
    ...(category ? { category } : {}),
    ...(runtime === 'native' ? {} : { platform: 'any', runtime }),
    version,
    framework: '^1.2.0',
    skills: ['skills'],
    permissions: ['tools.call'],
    ...(runtime === 'native'
      ? {
          backend: { kind: 'native', executables: { native: 'bin/backend' }, args: [] },
          implementations: [{ id: `${id}.tools`, extension: 'framework.tool-provider', contract: '^1.0.0' }],
        }
      : runtime === 'wasm'
        ? {
            backend: {
              kind: 'wasm',
              module: wasmModule,
              wit_version: '1.0.0',
              limits: { memory_mib: 64, fuel: 10000000, timeout_ms: 30000 },
            },
          }
        : {}),
    mcp: [],
    http_tools: [],
    oauth2_providers: [],
    external_accounts: [],
    plugins: [],
    extension_points: [],
    dependencies: [],
    resources,
  };
  files.set('manifest.json', json(manifest));

  files.set('tron/surfaces.json', json({
    version: 1,
    entry: 'ui/client.js',
    style: 'ui/client.css',
    permissions: ['tools.call'],
    surfaces: [
      { id: 'overview', slot: 'page', mode: 'native', title: { 'zh-CN': name, 'en-US': name }, keepAlive: true },
      { id: 'topbar-action', slot: 'topbar.action', title: { 'zh-CN': '示例操作', 'en-US': 'Example action' }, order: 100 },
    ],
  }));

  if (withAgent) {
    files.set('tron/agents.json', json({
      version: 1,
      isolatePackCapabilities: true,
      agents: [{
        code: 'assistant',
        name: { 'zh-CN': agentName('助手'), 'en-US': agentName(' Assistant') },
        description: { 'zh-CN': '使用本包工具处理任务', 'en-US': 'Handles tasks with this pack\'s tools' },
        rolePrompt: `You are the built-in assistant for the ${name} capability pack. Use this pack's tools to complete the user's request and report the result clearly.`,
        groupName: 'Capability',
        bindPackTools: true,
        bindPackMcp: true,
        bindPackSkills: true,
      }],
    }));
  }

  if (withAvatars) {
    files.set('tron/avatars.json', json({
      version: 1,
      avatars: [{
        id: 'default',
        label: { 'zh-CN': agentName('默认头像', 60), 'en-US': agentName(' Default', 60) },
        file: 'avatars/default.svg',
        pixelated: false,
      }],
    }));
  }

  const domain = `${id.replaceAll(/[.-]/g, '_').toUpperCase()}_DOMAIN`;
  const menu = `${id.replaceAll(/[.-]/g, '_').toUpperCase()}_OVERVIEW`;
  files.set('tron/navigation.json', json({
    version: 1,
    domains: [{ code: domain, name: { 'zh-CN': name, 'en-US': name } }],
    menus: [{ code: menu, name: { 'zh-CN': '概览', 'en-US': 'Overview' }, menuType: 'PackPage', pageCode: 'overview' }],
    layouts: { [domain]: [{ menuCode: menu, position: 0 }] },
  }));

  const destination = path.resolve(options.out);
  fs.mkdirSync(path.dirname(destination), { recursive: true });
  // Non-recursive mkdir provides exclusive ownership; never write into an existing directory.
  fs.mkdirSync(destination);
  try {
    for (const [relative, content] of files) {
      const output = path.join(destination, relative);
      fs.mkdirSync(path.dirname(output), { recursive: true });
      fs.writeFileSync(output, content, { flag: 'wx' });
    }
    if (runtime !== 'wasm') checkProject(destination);
  } catch (error) {
    fs.rmSync(destination, { recursive: true, force: true });
    throw error;
  }
  const next = runtime === 'wasm'
    ? '接下来填写 wasm-src 业务实现，执行 make install、make build（需已安装 wasm32-wasip2 target）。'
    : '接下来填写业务实现，再执行 make install、make lint 和 make build。';
  console.log(`已生成完整能力包项目（${runtime}）：${destination}\n${next}`);
}

try {
  if (Number(process.versions.node.split('.')[0]) < 22) throw new Error('需要 Node.js >= 22');
  const { positionals, values } = parseArgs({
    allowPositionals: true,
    options: {
      id: { type: 'string' },
      name: { type: 'string' },
      out: { type: 'string' },
      version: { type: 'string' },
      runtime: { type: 'string' },
      category: { type: 'string' },
      help: { type: 'boolean' },
      'with-agent': { type: 'boolean' },
      'with-avatars': { type: 'boolean' },
    },
  });
  if (values.help || positionals.length === 0 || positionals[0] === 'help') console.log(usage);
  else if (positionals.length === 1 && positionals[0] === 'create') create(values);
  else throw new Error(usage);
} catch (error) {
  console.error(`错误：${error.message}`);
  process.exitCode = 1;
}
