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

const usage = `Tron capability pack full template (aligned with Framework ^1.2.0)
  tron-cap create --id com.example.assistant --name "Example Assistant" --out ./example-assistant \\
    [--version 0.1.0] [--runtime native|wasm|declarative] [--category productivity] \\
    [--with-agent] [--with-avatars] [--with-themes]

Runtimes:
  native       (default) Tier 3 native sidecar (native/), builds a platform-specific ZIP
  wasm         Tier 2b wasm32-wasip2 sandbox component (wasm-src/ → wasm/*.wasm), builds a universal ZIP
  declarative  Tier 2a declarative pack (no backend; supports http_tools/mcp/oauth2/skills/surfaces), builds a universal ZIP

Optional contributions:
  --with-agent    Generate tron/agents.json dedicated internal agent (isolatePackCapabilities: true)
  --with-avatars  Generate tron/avatars.json and avatars/default.svg optional agent avatar
  --with-themes   Generate tron/themes.json and unpacked v3 themes/<slug>/skin.json appearance theme

Pre-creates skills, ui, tron, mcp, resources, scripts, and the matching runtime directory; refuses to overwrite an existing directory.
Requires Node.js >= 22; native builds also require Rust/Cargo, and wasm builds also require the wasm32-wasip2 target.`;

function create(options) {
  const id = options.id;
  const name = options.name ?? id;
  const version = options.version ?? '0.1.0';
  const runtime = options.runtime ?? 'native';
  const category = options.category?.trim() || undefined;
  assertIdentity(id);
  assertVersion(version);
  if (!RUNTIMES.has(runtime)) throw new Error(`Unsupported --runtime: ${runtime} (expected native, wasm, or declarative)`);
  if (!options.out) throw new Error('--out is required');
  if (typeof name !== 'string' || !name.trim() || name.length > 120 || /[\x00-\x1f\x7f-\u009f]/.test(name)) {
    throw new Error('Name must be a single-line string of 1–120 characters');
  }
  if (category !== undefined && !/^[a-z0-9][a-z0-9_-]{0,63}$/.test(category)) {
    throw new Error('category must be 1–64 lowercase letters, digits, underscores, or hyphens, starting with a letter or digit');
  }

  // Tron caps dedicated agent names at 100 characters while pack names allow 120.
  // Truncate by Unicode code points when appending the suffix so agent names stay
  // within the limit without splitting surrogate pairs.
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
    throw new Error(`Unknown template parameter: ${match}`);
  });

  const files = new Map();
  function collect(directory, relative = '') {
    for (const entry of fs.readdirSync(directory, { withFileTypes: true })) {
      if (entry.isSymbolicLink()) throw new Error('Template must not contain symbolic links');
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
  const withThemes = Boolean(options['with-themes']);
  if (withAvatars) collect(path.join(optionalTemplates, 'avatars'), 'avatars');

  for (const file of ['pack.mjs', 'archive.mjs', 'project.mjs']) {
    files.set(`scripts/${file}`, fs.readFileSync(path.join(scripts, file)));
  }

  const json = value => `${JSON.stringify(value, null, 2)}\n`;
  const resources = ['README.md', 'resources/guide.md', 'tron/surfaces.json', 'tron/navigation.json', 'ui/client.js', 'ui/client.css'];
  if (withAgent) resources.push('tron/agents.json');
  if (withAvatars) resources.push('tron/avatars.json', 'avatars/default.svg');
  const themeId = slug.toLowerCase().replace(/[^a-z0-9-]/g, '-').slice(0, 64);
  const themeSkinFile = `themes/${themeId}/skin.json`;
  if (withThemes) resources.push('tron/themes.json', themeSkinFile);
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

  if (withThemes) {
    files.set('tron/themes.json', json({
      version: 1,
      themes: [{ file: themeSkinFile }],
    }));
    files.set(themeSkinFile, json({
      id: themeId,
      name,
      version: 3,
      variants: {
        light: {
          '--color-background': '#fdf8f8',
          '--color-on-surface': '#1c1b1b',
          '--color-primary': '#245b8a',
          '--color-on-primary': '#ffffff',
        },
        dark: {
          '--color-background': '#0d1117',
          '--color-on-surface': '#e6edf3',
          '--color-primary': '#58a6ff',
          '--color-on-primary': '#0d1117',
        },
      },
      layout: {},
      resources: { background: null, font: null, css: null },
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
    ? 'Next, implement the business logic in wasm-src, then run make install and make build (requires the wasm32-wasip2 target).'
    : 'Next, implement the business logic, then run make install, make lint, and make build.';
  console.log(`Generated full capability pack project (${runtime}): ${destination}\n${next}`);
}

try {
  if (Number(process.versions.node.split('.')[0]) < 22) throw new Error('Node.js >= 22 is required');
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
      'with-themes': { type: 'boolean' },
    },
  });
  if (values.help || positionals.length === 0 || positionals[0] === 'help') console.log(usage);
  else if (positionals.length === 1 && positionals[0] === 'create') create(values);
  else throw new Error(usage);
} catch (error) {
  console.error(`Error: ${error.message}`);
  process.exitCode = 1;
}
