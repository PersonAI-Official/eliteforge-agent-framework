import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { pathToFileURL } from 'node:url';
import { archive } from './archive.mjs';

export function assertIdentity(id) {
  if (typeof id !== 'string' || id.length > 48 || !/^[a-z][a-z0-9]*(?:[.-][a-z0-9]+)*$/.test(id)) {
    throw new Error('Pack ID must be 1–48 lowercase letters, digits, dots, or hyphens, starting with a letter and without consecutive separators');
  }
}
export function assertVersion(version) {
  const number = '(?:0|[1-9][0-9]*)';
  if (typeof version !== 'string' || !new RegExp(`^${number}\\.${number}\\.${number}(?:-[0-9A-Za-z-]+(?:\\.[0-9A-Za-z-]+)*)?(?:\\+[0-9A-Za-z-]+(?:\\.[0-9A-Za-z-]+)*)?$`).test(version)) throw new Error('Version must be valid SemVer');
  for (const part of (version.split('+')[0].split('-').slice(1).join('-') || '').split('.')) {
    if (/^0[0-9]+$/.test(part)) throw new Error('SemVer prerelease numeric identifiers must not have leading zeros');
  }
}
export function safeFile(root, relative, directory = false) {
  if (typeof relative !== 'string' || !relative || /[\\:\x00-\x1f]/.test(relative)) throw new Error(`Invalid path: ${relative}`);
  const parts = relative.split('/');
  let current = root;
  for (const part of parts) {
    if (!part || part === '.' || part === '..' || /[. ]$/.test(part) || /^(con|prn|aux|nul|com[1-9]|lpt[1-9])(?:\.|$)/i.test(part)) throw new Error(`Invalid path: ${relative}`);
    current = path.join(current, part);
    if (fs.lstatSync(current).isSymbolicLink()) throw new Error(`Symbolic links are not allowed: ${relative}`);
  }
  const stat = fs.statSync(current);
  if (directory ? !stat.isDirectory() : !stat.isFile()) throw new Error(`Path type mismatch: ${relative}`);
  return current;
}
const readJson = (root, name) => JSON.parse(fs.readFileSync(safeFile(root, name), 'utf8'));
export function collectDirectory(root, relative, files) {
  const directory = safeFile(root, relative, true);
  for (const name of fs.readdirSync(directory).sort()) {
    const item = `${relative}/${name}`;
    const stat = fs.lstatSync(path.join(root, item));
    if (stat.isDirectory()) collectDirectory(root, item, files);
    else files.set(item, fs.readFileSync(safeFile(root, item)));
  }
}
export function run(command, args, cwd, capture = false) {
  const result = spawnSync(command, args, { cwd, encoding: 'utf8', stdio: capture ? ['ignore', 'pipe', 'inherit'] : 'inherit', maxBuffer: 16 * 1024 * 1024 });
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error(`${command} failed (${result.status ?? result.signal})`);
  return result.stdout;
}

/**
 * Mirror Tron's `http_declaration_call_name`: derive the runtime call name from
 * `callName` (when non-empty) or the declaration `id`. `http_tools[].name` is
 * display metadata and is NOT a valid matchTools identity.
 */
function httpToolCallName(declaration) {
  const declared = typeof declaration?.callName === 'string' ? declaration.callName : declaration?.call_name;
  const raw = typeof declared === 'string' && declared.trim() ? declared : declaration?.id;
  if (typeof raw !== 'string') return null;
  const safe = [...raw].map(ch => /^[A-Za-z0-9_-]$/.test(ch) ? ch : '_').join('');
  if (safe && safe.length <= 64) return safe;
  return `http_tool_${createHash('sha256').update(raw).digest('hex').slice(0, 16)}`;
}

/** Mirror Tron's runtime tool token sanitizer: keep ASCII alnum, `_` and `-`. */
function sanitizeToolToken(value) {
  return [...value].map(ch => /^[A-Za-z0-9_-]$/.test(ch) ? ch : '_').join('');
}

function isHttpUrl(value) {
  return typeof value === 'string' && (value.startsWith('http://') || value.startsWith('https://'));
}

function validatePlatform(platform) {
  if (platform === 'any') return;
  if (typeof platform !== 'string') throw new Error(`Invalid platform: ${platform}`);
  const parts = platform.split('-');
  if (parts.length !== 2 || !['macos', 'windows', 'linux', 'wsl'].includes(parts[0]) || !['aarch64', 'x86_64'].includes(parts[1])) {
    throw new Error(`Invalid platform: ${platform} (expected any or <macos|windows|linux|wsl>-<aarch64|x86_64>)`);
  }
}

/**
 * Classify the manifest backend so checks and build steps can dispatch through
 * `BACKEND_HANDLERS` instead of branching on `manifest.backend` truthiness.
 * Legacy native manifests omit `kind`; a missing backend means no executable
 * backend (`none`). Adding a backend kind only adds one table entry.
 */
export function backendKind(manifest) {
  if (!manifest.backend) return 'none';
  const kind = manifest.backend.kind;
  if (kind === undefined || kind === null || kind === 'native') return 'native';
  if (kind === 'wasm') return 'wasm';
  throw new Error(`Unknown backend.kind: ${kind}`);
}

function checkManifestMetadata(manifest, kind) {
  const hasPlatform = manifest.platform !== undefined && manifest.platform !== null;
  const hasRuntime = manifest.runtime !== undefined && manifest.runtime !== null;
  if (hasPlatform !== hasRuntime) throw new Error('platform and runtime must either both be present or both be omitted');
  if (hasPlatform) {
    validatePlatform(manifest.platform);
    if (!['declarative', 'wasm', 'native'].includes(manifest.runtime)) throw new Error(`Unknown runtime: ${manifest.runtime}`);
    if (manifest.runtime === 'declarative') {
      if (manifest.platform !== 'any' || kind !== 'none') throw new Error('declarative packs must declare platform: "any" and omit backend');
      if (manifest.implementations?.length) throw new Error('declarative packs must not declare implementations');
    } else if (manifest.runtime === 'wasm') {
      if (manifest.platform !== 'any' || kind !== 'wasm') throw new Error('wasm packs must declare platform: "any" and backend.kind: "wasm"');
    } else if (manifest.platform === 'any' || kind !== 'native') {
      throw new Error('native packs must declare a concrete platform and backend.kind: "native"');
    }
  }
  if (manifest.description !== undefined && manifest.description !== null) {
    if (typeof manifest.description !== 'object' || Array.isArray(manifest.description)) throw new Error('manifest.description must be a locale object');
    for (const [locale, text] of Object.entries(manifest.description)) {
      if (typeof text !== 'string') throw new Error(`manifest.description.${locale} must be a string`);
    }
  }
  if (manifest.category !== undefined && manifest.category !== null) {
    if (typeof manifest.category !== 'string' || !manifest.category.trim()) throw new Error('manifest.category must be a non-empty string');
  }
  if (manifest.config_schema !== undefined && manifest.config_schema !== null) {
    if (typeof manifest.config_schema !== 'object' || Array.isArray(manifest.config_schema)) throw new Error('manifest.config_schema must be a JSON object');
  }
  if (manifest.http_tools !== undefined) {
    if (!Array.isArray(manifest.http_tools)) throw new Error('manifest.http_tools must be an array');
    const seen = new Set();
    const methods = new Set(['GET', 'POST', 'PUT', 'PATCH', 'DELETE']);
    for (const tool of manifest.http_tools) {
      if (!tool || typeof tool !== 'object' || Array.isArray(tool)) throw new Error('http_tools entries must be objects');
      if (typeof tool.id !== 'string' || !tool.id.trim() || seen.has(tool.id)) throw new Error(`Invalid or duplicate http_tools.id: ${tool.id}`);
      seen.add(tool.id);
      if (typeof tool.name !== 'string' || !tool.name.trim()) throw new Error(`http_tools ${tool.id} is missing name`);
      if (!methods.has(tool.method)) throw new Error(`http_tools ${tool.id} has invalid method: ${tool.method}`);
      const urlTemplate = tool.urlTemplate ?? tool.url_template;
      if (typeof urlTemplate !== 'string' || !urlTemplate.startsWith('https://')) throw new Error(`http_tools ${tool.id} urlTemplate must use https://`);
      const allowedHosts = tool.allowedHosts ?? tool.allowed_hosts;
      if (!Array.isArray(allowedHosts) || !allowedHosts.length || allowedHosts.some(h => typeof h !== 'string' || !h.trim() || h.includes('*'))) {
        throw new Error(`http_tools ${tool.id} allowedHosts must be a non-empty array of exact hostnames`);
      }
      const opKind = tool.operationKind ?? tool.operation_kind;
      if (opKind !== undefined && !['query', 'command'].includes(opKind)) throw new Error(`http_tools ${tool.id} operationKind must be query or command`);
      if (tool.method !== 'GET' && opKind === undefined) throw new Error(`http_tools ${tool.id} non-GET request must explicitly declare operationKind`);
    }
  }
}

function checkNavigation(navigation, pageIds, widgetIds, packId) {
  if (navigation.version !== 1) throw new Error('Navigation declaration version must be 1');
  const domains = new Set(), menus = new Map();
  const menuTypes = new Set(['Group', 'PackPage', 'ExternalLink', 'Widget']);
  for (const [kind, entries] of [['domains', navigation.domains], ['menus', navigation.menus]]) {
    if (!Array.isArray(entries)) throw new Error(`navigation.${kind} must be an array`);
    for (const entry of entries) {
      const codes = kind === 'domains' ? domains : menus;
      if (typeof entry.code !== 'string' || !/^[A-Z0-9_]{1,64}$/.test(entry.code) || codes.has(entry.code)) throw new Error(`Invalid or duplicate navigation code: ${entry.code}`);
      for (const locale of ['zh-CN', 'en-US']) if (typeof entry.name?.[locale] !== 'string' || !entry.name[locale].trim()) throw new Error(`Navigation name is missing ${locale}: ${entry.code}`);
      if (kind === 'domains') {
        if (entry.mainAgentPrompt !== undefined && entry.mainAgentPrompt !== null) {
          const prompt = entry.mainAgentPrompt;
          if (!prompt || typeof prompt !== 'object' || Array.isArray(prompt)) throw new Error(`Domain ${entry.code} mainAgentPrompt must be an object`);
          if (prompt.mode !== undefined && !['Append', 'Override'].includes(prompt.mode)) throw new Error(`Domain ${entry.code} mainAgentPrompt.mode only supports Append or Override`);
          if (typeof prompt.content !== 'string' || !prompt.content.trim() || Buffer.byteLength(prompt.content, 'utf8') > 65536) {
            throw new Error(`Domain ${entry.code} mainAgentPrompt.content must be non-empty and at most 65,536 bytes`);
          }
        }
        domains.add(entry.code);
      } else {
        if (!menuTypes.has(entry.menuType)) throw new Error(`Invalid navigation menu type: ${entry.code} (${entry.menuType})`);
        menus.set(entry.code, entry);
      }
    }
  }
  for (const menu of menus.values()) {
    if (menu.menuType === 'Group') {
      if (menu.pageCode != null || menu.url != null) throw new Error(`Group menu must not specify pageCode or url: ${menu.code}`);
      continue;
    }
    if (menu.menuType === 'PackPage') {
      if (menu.url != null || typeof menu.pageCode !== 'string' || !pageIds.has(menu.pageCode)) throw new Error(`PackPage menu references unknown page: ${menu.pageCode}`);
      continue;
    }
    if (menu.menuType === 'ExternalLink') {
      if (menu.pageCode != null || !isHttpUrl(menu.url)) throw new Error(`ExternalLink menu must specify an http(s) URL: ${menu.code}`);
      continue;
    }
    const prefix = `pack:${packId}/`;
    if (menu.url != null || typeof menu.pageCode !== 'string' || !menu.pageCode.startsWith(prefix)) throw new Error(`Widget menu must use pack:${packId}/<surfaceId>: ${menu.code}`);
    const widgetId = menu.pageCode.slice(prefix.length);
    if (!widgetId || widgetId.includes('/') || !widgetIds.has(widgetId)) throw new Error(`Widget menu references unknown sidebar.widget surface: ${menu.pageCode}`);
  }
  if (!navigation.layouts || Array.isArray(navigation.layouts) || typeof navigation.layouts !== 'object') throw new Error('navigation.layouts must be an object');
  for (const [domain, layout] of Object.entries(navigation.layouts)) {
    if (!domains.has(domain) || !Array.isArray(layout)) throw new Error(`Layout domain does not exist or layout format is invalid: ${domain}`);
    const items = new Map(), positions = new Set();
    for (const item of layout) {
      if (!menus.has(item.menuCode) || items.has(item.menuCode)) throw new Error(`Layout menu does not exist or is duplicated: ${item.menuCode}`);
      if (!Number.isSafeInteger(item.position) || item.position < 0) throw new Error('Menu position must be a non-negative integer');
      const position = JSON.stringify([item.parentMenuCode ?? null, item.position]);
      if (positions.has(position)) throw new Error('Menu position must be unique under the same parent');
      positions.add(position);
      items.set(item.menuCode, item);
    }
    for (const item of items.values()) {
      const visited = new Set([item.menuCode]);
      let parent = item.parentMenuCode;
      while (parent !== undefined && parent !== null) {
        if (visited.has(parent) || !items.has(parent) || menus.get(parent)?.menuType !== 'Group') throw new Error(`Parent menu does not exist, is not a Group, or forms a cycle: ${parent}`);
        visited.add(parent);
        parent = items.get(parent).parentMenuCode;
      }
    }
  }
}

/** Validate `tron/agents.json` when the pack declares dedicated agents. */
function checkAgents(root, files) {
  if (!fs.existsSync(path.join(root, 'tron/agents.json'))) return;
  if (!files.has('tron/agents.json')) throw new Error('tron/agents.json must be listed in resources');
  if (files.get('tron/agents.json').length > 256 * 1024) throw new Error('tron/agents.json must not exceed 256 KiB');
  const agents = readJson(root, 'tron/agents.json');
  if (!agents || typeof agents !== 'object' || Array.isArray(agents)) throw new Error('tron/agents.json must be an object');
  for (const key of Object.keys(agents)) if (!['version', 'isolatePackCapabilities', 'agents'].includes(key)) throw new Error(`tron/agents.json has unknown field: ${key}`);
  const agentList = agents.agents === undefined ? [] : agents.agents;
  if (agents.version !== 1 || !Array.isArray(agentList) || agentList.length > 8) throw new Error('agents declaration version or count violates contract');
  if (agents.isolatePackCapabilities !== undefined && typeof agents.isolatePackCapabilities !== 'boolean') throw new Error('isolatePackCapabilities must be a boolean');
  const codes = new Set();
  const agentFields = new Set(['code', 'name', 'description', 'rolePrompt', 'groupName', 'bindPackTools', 'bindPackMcp', 'bindPackSkills']);
  const checkLocalizedText = (value, limit, label) => {
    if (typeof value !== 'string' || !value.trim()) throw new Error(`${label} is missing or empty`);
    if ([...value.trim()].length > limit) throw new Error(`${label} exceeds ${limit} characters`);
    if (/[\u0000-\u001f\u007f-\u009f]/.test(value)) throw new Error(`${label} must not contain control characters`);
  };
  for (const agent of agentList) {
    if (!agent || typeof agent !== 'object' || Array.isArray(agent)) throw new Error('Dedicated agent declaration must be an object');
    for (const key of Object.keys(agent)) if (!agentFields.has(key)) throw new Error(`Dedicated agent has unknown field: ${key}`);
    if (typeof agent?.code !== 'string' || !/^[a-z0-9_-]{1,32}$/.test(agent.code) || codes.has(agent.code)) throw new Error('Invalid or duplicate dedicated agent code');
    codes.add(agent.code);
    if (!agent.name || typeof agent.name !== 'object' || Array.isArray(agent.name)) throw new Error(`Dedicated agent ${agent.code} is missing name object`);
    for (const [locale, text] of Object.entries(agent.name)) if (typeof text !== 'string') throw new Error(`Dedicated agent ${agent.code} ${locale} name must be a string`);
    for (const locale of ['zh-CN', 'en-US']) checkLocalizedText(agent.name[locale], 100, `Dedicated agent ${agent.code} ${locale} name`);
    if (agent.description !== undefined) {
      if (!agent.description || typeof agent.description !== 'object' || Array.isArray(agent.description)) throw new Error(`Dedicated agent ${agent.code} description must be an object`);
      for (const [locale, text] of Object.entries(agent.description)) if (typeof text !== 'string') throw new Error(`Dedicated agent ${agent.code} ${locale} description must be a string`);
      if (Object.keys(agent.description).length) {
        for (const locale of ['zh-CN', 'en-US']) checkLocalizedText(agent.description[locale], 200, `Dedicated agent ${agent.code} ${locale} description`);
      }
    }
    if (typeof agent.rolePrompt !== 'string' || !agent.rolePrompt.trim()) throw new Error(`Dedicated agent ${agent.code} is missing rolePrompt`);
    if (Buffer.byteLength(agent.rolePrompt, 'utf8') > 65536) throw new Error(`Dedicated agent ${agent.code} rolePrompt exceeds 65,536 bytes`);
    if (agent.groupName !== undefined && agent.groupName !== null) {
      if (typeof agent.groupName !== 'string' || [...agent.groupName.trim()].length > 60 || /[\u0000-\u001f\u007f-\u009f]/.test(agent.groupName.trim())) throw new Error(`Dedicated agent ${agent.code} groupName must be a single-line string of at most 60 characters`);
    }
    for (const field of ['bindPackTools', 'bindPackMcp', 'bindPackSkills']) if (agent[field] !== undefined && typeof agent[field] !== 'boolean') throw new Error(`Dedicated agent ${agent.code} ${field} must be a boolean`);
  }
}

/** Validate `tron/avatars.json` mirroring Tron's `host_avatars.rs`. */
function checkAvatars(root, files) {
  if (!fs.existsSync(path.join(root, 'tron/avatars.json'))) return;
  if (!files.has('tron/avatars.json')) throw new Error('tron/avatars.json must be listed in resources');
  if (files.get('tron/avatars.json').length > 256 * 1024) throw new Error('tron/avatars.json must not exceed 256 KiB');
  const data = readJson(root, 'tron/avatars.json');
  if (!data || typeof data !== 'object' || Array.isArray(data)) throw new Error('tron/avatars.json must be an object');
  for (const key of Object.keys(data)) if (!['version', 'avatars'].includes(key)) throw new Error(`tron/avatars.json has unknown field: ${key}`);
  const list = data.avatars === undefined ? [] : data.avatars;
  if (data.version !== 1 || !Array.isArray(list) || list.length > 64) throw new Error('avatars declaration version or count violates contract (max 64)');
  const ids = new Set();
  const avatarFields = new Set(['id', 'label', 'file', 'pixelated']);
  const imageExts = new Set(['.png', '.jpg', '.jpeg', '.gif', '.webp', '.svg', '.ico']);
  for (const avatar of list) {
    if (!avatar || typeof avatar !== 'object' || Array.isArray(avatar)) throw new Error('Avatar declaration must be an object');
    for (const key of Object.keys(avatar)) if (!avatarFields.has(key)) throw new Error(`Avatar declaration has unknown field: ${key}`);
    if (typeof avatar.id !== 'string' || !/^[a-z0-9][a-z0-9_-]{0,31}$/.test(avatar.id) || ids.has(avatar.id)) throw new Error(`Invalid or duplicate avatar id: ${avatar.id}`);
    ids.add(avatar.id);
    if (!avatar.label || typeof avatar.label !== 'object' || Array.isArray(avatar.label)) throw new Error(`Avatar ${avatar.id} is missing label object`);
    for (const [locale, text] of Object.entries(avatar.label)) {
      if (!locale.trim() || [...locale.trim()].length > 32 || /[\u0000-\u001f\u007f-\u009f]/.test(locale)) throw new Error(`Avatar ${avatar.id} has invalid locale: ${locale}`);
      if (typeof text !== 'string' || !text.trim() || [...text.trim()].length > 60 || /[\u0000-\u001f\u007f-\u009f]/.test(text)) throw new Error(`Avatar ${avatar.id} ${locale} label must be a non-empty single-line string of at most 60 characters`);
    }
    for (const locale of ['zh-CN', 'en-US']) if (!avatar.label[locale]?.trim()) throw new Error(`Avatar ${avatar.id} is missing ${locale} label`);
    if (typeof avatar.file !== 'string' || !imageExts.has(path.extname(avatar.file).toLowerCase())) throw new Error(`Avatar ${avatar.id} has unsupported image type: ${avatar.file}`);
    safeFile(root, avatar.file);
    if (!files.has(avatar.file)) throw new Error(`Avatar ${avatar.id} file must be listed in manifest.resources: ${avatar.file}`);
    if (files.get(avatar.file).length > 2 * 1024 * 1024) throw new Error(`Avatar ${avatar.id} file must not exceed 2 MiB`);
    if (avatar.pixelated !== undefined && typeof avatar.pixelated !== 'boolean') throw new Error(`Avatar ${avatar.id} pixelated must be a boolean`);
  }
}

/** Validate `tron/themes.json` mirroring Tron's `host_themes.rs`. */
function checkThemes(root, files, manifest) {
  if (!fs.existsSync(path.join(root, 'tron/themes.json'))) return;
  if (!files.has('tron/themes.json')) throw new Error('tron/themes.json must be listed in resources');
  if (files.get('tron/themes.json').length > 256 * 1024) throw new Error('tron/themes.json must not exceed 256 KiB');
  if (!manifest.id || /[\/:\s\x00-\x1f\x7f]/.test(manifest.id)) throw new Error(`Invalid pack id for theme namespace: ${manifest.id}`);
  const data = readJson(root, 'tron/themes.json');
  if (!data || typeof data !== 'object' || Array.isArray(data)) throw new Error('tron/themes.json must be an object');
  for (const key of Object.keys(data)) if (!['version', 'themes'].includes(key)) throw new Error(`tron/themes.json has unknown field: ${key}`);
  const list = data.themes === undefined ? [] : data.themes;
  if (data.version !== 1 || !Array.isArray(list) || list.length > 16) throw new Error('themes declaration version or count violates contract (max 16)');
  const seenFiles = new Set();
  const seenIds = new Set();
  const requiredTokens = ['--color-background', '--color-on-surface', '--color-primary', '--color-on-primary'];
  const imageExts = new Set(['.png', '.jpg', '.jpeg', '.webp', '.gif']);
  const fontExts = new Set(['.woff', '.woff2', '.ttf', '.otf']);
  for (const theme of list) {
    if (!theme || typeof theme !== 'object' || Array.isArray(theme)) throw new Error('Theme declaration must be an object');
    for (const key of Object.keys(theme)) if (key !== 'file') throw new Error(`Theme declaration has unknown field: ${key}`);
    if (typeof theme.file !== 'string' || !theme.file.endsWith('.json')) throw new Error(`Theme file must end with .json: ${theme.file}`);
    if (seenFiles.has(theme.file)) throw new Error(`Duplicate theme file in tron/themes.json: ${theme.file}`);
    seenFiles.add(theme.file);
    safeFile(root, theme.file);
    if (!files.has(theme.file)) throw new Error(`Theme file must be listed in manifest.resources: ${theme.file}`);
    if (files.get(theme.file).length > 256 * 1024) throw new Error(`Theme file must not exceed 256 KiB: ${theme.file}`);
    const skin = readJson(root, theme.file);
    if (!skin || typeof skin !== 'object' || Array.isArray(skin)) throw new Error(`Invalid theme JSON: ${theme.file}`);
    for (const key of Object.keys(skin)) if (!['id', 'name', 'version', 'variants', 'layout', 'resources'].includes(key)) throw new Error(`Theme ${theme.file} has unknown field: ${key}`);
    if (typeof skin.id !== 'string' || !/^[a-z0-9-]{1,64}$/.test(skin.id)) throw new Error(`Invalid theme id in ${theme.file}: ${skin.id}`);
    if (seenIds.has(skin.id)) throw new Error(`Duplicate theme id in tron/themes.json: ${skin.id}`);
    seenIds.add(skin.id);
    if (typeof skin.name !== 'string' || !skin.name.trim() || skin.name.length > 120) throw new Error(`Theme ${skin.id} name must be 1–120 bytes`);
    if (skin.version !== 3) throw new Error(`Theme ${skin.id} must use protocol version 3`);
    for (const mode of ['light', 'dark']) {
      const palette = skin.variants?.[mode];
      if (!palette || typeof palette !== 'object' || Array.isArray(palette)) throw new Error(`Theme ${skin.id} is missing variants.${mode}`);
      for (const token of requiredTokens) if (!(token in palette)) throw new Error(`Theme ${skin.id} variants.${mode} is missing ${token}`);
    }
    const dirRel = theme.file.includes('/') ? theme.file.slice(0, theme.file.lastIndexOf('/')) : '';
    const resolveAsset = rel => (dirRel ? `${dirRel}/${rel}` : rel);
    const resources = skin.resources ?? {};
    for (const key of Object.keys(resources)) if (!['background', 'font', 'css'].includes(key)) throw new Error(`Theme ${skin.id} resources has unknown field: ${key}`);
    for (const [key, allowed, maxBytes] of [['background', imageExts, 20 * 1024 * 1024], ['font', fontExts, 20 * 1024 * 1024], ['css', new Set(['.css']), 1024 * 1024]]) {
      const value = resources[key];
      if (value === undefined || value === null) continue;
      if (typeof value !== 'string') throw new Error(`Theme ${skin.id} resources.${key} must be a string or null`);
      if (key !== 'css' && value.startsWith('https://')) continue;
      if (!allowed.has(path.extname(value).toLowerCase())) throw new Error(`Theme ${skin.id} resources.${key} has unsupported extension: ${value}`);
      const packRel = resolveAsset(value);
      safeFile(root, packRel);
      if (!files.has(packRel)) throw new Error(`Theme ${skin.id} resource must be listed in manifest.resources: ${packRel}`);
      if (files.get(packRel).length > maxBytes) throw new Error(`Theme ${skin.id} resource exceeds size limit: ${packRel}`);
      if (key === 'css') {
        const css = files.get(packRel).toString('utf8');
        for (const match of css.matchAll(/url\(\s*['"]?([^)'"\s]+)['"]?\s*\)/gi)) {
          const ref = match[1];
          const refRel = resolveAsset(ref);
          safeFile(root, refRel);
          if (!files.has(refRel)) throw new Error(`Theme ${skin.id} CSS url() asset must be listed in manifest.resources: ${refRel}`);
        }
      }
    }
  }
}

/** Validate `tron/surfaces.json` and return the page/widget surface ids. */
function checkSurfaces(root, files, manifest, kind) {
  const surfaces = readJson(root, 'tron/surfaces.json');
  if (!files.has('tron/surfaces.json')) throw new Error('tron/surfaces.json must be listed in resources');
  if (surfaces.version !== 1 || !Array.isArray(surfaces.surfaces) || surfaces.surfaces.length > 32) throw new Error('Surface declaration version or count violates contract');
  const slots = new Set(['page', 'sidebar.widget', 'topbar.action', 'right-panel.tab', 'bottom-panel.tab', 'shell.overlay', 'workspace.home', 'settings.page', 'chat.composer.action', 'chat.tool-card', 'chat.message.action']);
  const scopes = new Set(['global', 'chat', 'topic', 'task']);
  const messageRoles = new Set(['user', 'assistant']);
  const surfaceIds = new Set();
  const pageIds = new Set();
  const widgetIds = new Set();
  let hasNativeSurface = false;
  for (const surface of surfaces.surfaces) {
    if (!surface || typeof surface !== 'object' || Array.isArray(surface)) throw new Error('surface must be an object');
    if (typeof surface.id !== 'string' || !/^[A-Za-z0-9_-]{1,64}$/.test(surface.id) || surfaceIds.has(surface.id)) throw new Error('Invalid or duplicate surface ID');
    surfaceIds.add(surface.id);
    if (!slots.has(surface.slot)) throw new Error(`surface ${surface.id} has invalid slot: ${surface.slot}`);
    for (const locale of ['zh-CN', 'en-US']) if (typeof surface.title?.[locale] !== 'string' || !surface.title[locale].trim()) throw new Error(`surface ${surface.id} is missing non-empty ${locale} title`);
    if (surface.icon !== undefined && surface.icon !== null && (typeof surface.icon !== 'string' || !surface.icon.trim())) throw new Error(`surface ${surface.id} icon must be a non-empty string`);
    const mode = surface.mode === undefined ? 'native' : surface.mode;
    if (!['native', 'iframe'].includes(mode)) throw new Error(`surface ${surface.id} mode only supports native or iframe`);
    if (mode === 'iframe' && surface.slot !== 'page') throw new Error(`surface ${surface.id}: iframe is only allowed on the page slot`);
    if (surface.slot === 'page') pageIds.add(surface.id);
    if (surface.slot === 'sidebar.widget') widgetIds.add(surface.id);
    if (mode === 'iframe') {
      if (typeof surface.entry !== 'string' || !surface.entry) throw new Error(`iframe surface ${surface.id} must declare its own entry`);
      if (!surface.entry.endsWith('.html')) throw new Error(`iframe surface ${surface.id} entry must be an HTML file ending in .html`);
      if (!surface.entry.startsWith('ui/')) throw new Error(`iframe surface ${surface.id} entry must live under ui/`);
      safeFile(root, surface.entry);
      if (!files.has(surface.entry)) throw new Error(`iframe entry must be listed in resources: ${surface.entry}`);
    } else {
      if (surface.entry !== undefined && surface.entry !== null) throw new Error(`native surface ${surface.id} must not declare entry (entry is only for iframe)`);
      hasNativeSurface = true;
    }
    if (surface.order !== undefined && !Number.isSafeInteger(surface.order)) throw new Error(`surface ${surface.id} order must be an integer`);
    if (surface.keepAlive !== undefined && typeof surface.keepAlive !== 'boolean') throw new Error(`surface ${surface.id} keepAlive must be a boolean`);
    if (surface.placement !== undefined && !['actions', 'addon'].includes(surface.placement)) throw new Error(`surface ${surface.id} placement only supports actions or addon`);
    if (surface.scopes !== undefined && (!Array.isArray(surface.scopes) || surface.scopes.some(value => !scopes.has(value)))) throw new Error(`surface ${surface.id} scopes must only contain global/chat/topic/task`);
    if (surface.matchTools !== undefined) {
      if (surface.slot !== 'chat.tool-card') throw new Error(`surface ${surface.id}: matchTools is only allowed on chat.tool-card`);
      if (!Array.isArray(surface.matchTools) || !surface.matchTools.length || surface.matchTools.some(value => typeof value !== 'string' || !value.trim())) throw new Error(`surface ${surface.id} matchTools must be a non-empty string array`);
    }
    if (surface.messageRoles !== undefined) {
      if (surface.slot !== 'chat.message.action') throw new Error(`surface ${surface.id}: messageRoles is only allowed on chat.message.action`);
      if (!Array.isArray(surface.messageRoles) || !surface.messageRoles.length || surface.messageRoles.some(value => !messageRoles.has(value))) throw new Error(`surface ${surface.id} messageRoles must only contain user/assistant`);
    }
  }
  if (surfaces.permissions !== undefined && !Array.isArray(surfaces.permissions)) throw new Error('surfaces.permissions must be a string array');
  const declaredPermissions = new Set((manifest.permissions ?? []).map(value => typeof value === 'string' ? value.trim() : value));
  const seenPermissions = new Set();
  for (const raw of surfaces.permissions ?? []) {
    if (typeof raw !== 'string' || !raw.trim()) throw new Error('Each item in surfaces.permissions must be a non-empty string');
    const permission = raw.trim();
    if (permission.length > 128 || !/^(?:tools\.call|backend\.call|agent\.read|host\.[a-z0-9_-]+(?:\.[a-z0-9_-]+)*)$/.test(permission)) throw new Error(`Unknown UI permission: ${permission}`);
    if (seenPermissions.has(permission)) throw new Error(`Duplicate permission in surfaces.permissions: ${permission}`);
    seenPermissions.add(permission);
    if (!declaredPermissions.has(permission)) throw new Error(`Permission ${permission} in surfaces.permissions must also be listed in manifest.permissions`);
  }
  if (hasNativeSurface || (surfaces.entry !== undefined && surfaces.entry !== null)) {
    if (typeof surfaces.entry !== 'string' || !surfaces.entry.endsWith('.js')) throw new Error('Native surfaces require a top-level entry ending in .js');
    if (!surfaces.entry.startsWith('ui/')) throw new Error('Native entry must live under ui/');
    safeFile(root, surfaces.entry);
    if (!files.has(surfaces.entry)) throw new Error(`Native entry must be listed in resources: ${surfaces.entry}`);
    if (files.get(surfaces.entry).length > 4 * 1024 * 1024) throw new Error('Native entry must not exceed 4 MiB');
  }
  if (surfaces.style !== undefined && surfaces.style !== null) {
    if (typeof surfaces.style !== 'string' || !surfaces.style.endsWith('.css')) throw new Error('style must be a path ending in .css');
    if (!surfaces.style.startsWith('ui/')) throw new Error('style must live under ui/');
    safeFile(root, surfaces.style);
    if (!files.has(surfaces.style)) throw new Error(`style must be listed in resources: ${surfaces.style}`);
    if (files.get(surfaces.style).length > 1024 * 1024) throw new Error('style must not exceed 1 MiB');
  }
  const assetFiles = [...files].filter(([name]) => name.startsWith('ui/'));
  if (assetFiles.reduce((total, [, data]) => total + data.length, 0) > 16 * 1024 * 1024) throw new Error('UI static assets must not exceed 16 MiB in total');
  const ownedTools = new Set();
  for (const entry of manifest.tools ?? []) {
    if (typeof entry?.descriptor?.id === 'string') ownedTools.add(entry.descriptor.id);
    if (typeof entry?.descriptor?.call_name === 'string') ownedTools.add(entry.descriptor.call_name);
  }
  for (const tool of manifest.http_tools ?? []) {
    if (typeof tool?.id === 'string') ownedTools.add(tool.id);
    const callName = httpToolCallName(tool);
    if (callName) ownedTools.add(callName);
  }
  const ownedToolPrefixes = [];
  for (const server of manifest.mcp ?? []) {
    if (typeof server?.id !== 'string' || !server.id) continue;
    const prefix = `mcp_${sanitizeToolToken(server.id)}_`;
    ownedToolPrefixes.push(prefix, `tron.${prefix}`);
  }
  const toolOwned = name => {
    if (ownedTools.has(name)) return true;
    if (ownedToolPrefixes.some(prefix => name.startsWith(prefix) && /^[A-Za-z0-9_-]+$/.test(name.slice(prefix.length)))) return true;
    if (kind === 'wasm') {
      const wasmPrefix = `${manifest.id}__`;
      if (name.startsWith(wasmPrefix)) {
        const rest = name.slice(wasmPrefix.length);
        if (rest && /^[A-Za-z0-9_.-]+$/.test(rest)) return true;
      }
      const wasmPathPrefix = `wasm/${manifest.id}/`;
      if (name.startsWith(wasmPathPrefix) && name.length > wasmPathPrefix.length) return true;
    }
    return false;
  };
  if (kind !== 'native') for (const surface of surfaces.surfaces) for (const tool of surface.matchTools ?? []) if (!toolOwned(tool)) throw new Error(`surface ${surface.id} matchTools references a tool not owned by this pack: ${tool}`);
  return { pageIds, widgetIds };
}

function buildWasmSourceIfPresent(root, manifest) {
  const cargoPath = path.join(root, 'wasm-src/Cargo.toml');
  if (!fs.existsSync(cargoPath)) return;
  const cwd = path.join(root, 'wasm-src');
  const cargo = fs.readFileSync(cargoPath, 'utf8');
  if (cargo.match(/^version\s*=\s*"([^"]+)"/m)?.[1] !== manifest.version) throw new Error('wasm-src/Cargo.toml version does not match manifest.json');
  const pkgName = cargo.match(/^name\s*=\s*"([^"]+)"/m)?.[1];
  if (!pkgName) throw new Error('wasm-src/Cargo.toml is missing package.name');
  if (!fs.existsSync(path.join(cwd, 'Cargo.lock'))) run('cargo', ['generate-lockfile'], cwd);
  const output = run('cargo', ['build', '--locked', '--release', '--target', 'wasm32-wasip2', '--message-format=json-render-diagnostics'], cwd, true);
  const artifact = output.split('\n').filter(Boolean).map(line => JSON.parse(line)).findLast(message =>
    message.reason === 'compiler-artifact' && message.target?.name === pkgName.replaceAll('-', '_') && message.filenames?.some(f => f.endsWith('.wasm')),
  )?.filenames?.find(f => f.endsWith('.wasm'));
  if (!artifact) throw new Error('Cargo did not return a wasm32-wasip2 artifact');
  const target = path.join(root, manifest.backend.module);
  fs.mkdirSync(path.dirname(target), { recursive: true });
  fs.copyFileSync(artifact, target);
}

const BACKEND_HANDLERS = {
  native: {
    check(root, manifest) {
      const cargo = fs.readFileSync(safeFile(root, 'native/Cargo.toml'), 'utf8');
      if (cargo.match(/^version\s*=\s*"([^"]+)"/m)?.[1] !== manifest.version) throw new Error('native/Cargo.toml version does not match manifest.json');
      safeFile(root, 'native/src/main.rs');
      if (!manifest.implementations?.length) throw new Error('Native entry requires implementations');
    },
    build(root, manifest, files) {
      const cwd = path.join(root, 'native');
      if (!fs.existsSync(path.join(cwd, 'Cargo.lock'))) run('cargo', ['generate-lockfile'], cwd);
      const target = run('rustc', ['-vV'], cwd, true).match(/^host: (.+)$/m)?.[1];
      if (!target) throw new Error('Unable to read rustc host');
      const output = run('cargo', ['build', '--locked', '--release', '--target', target, '--message-format=json-render-diagnostics'], cwd, true);
      const artifact = output.split('\n').filter(Boolean).map(line => JSON.parse(line)).findLast(message => message.reason === 'compiler-artifact' && message.target?.name === 'capability-backend' && message.executable)?.executable;
      if (!artifact) throw new Error('Cargo did not return capability-backend executable');
      const os = { darwin: 'macos', linux: 'linux', win32: 'windows' }[process.platform];
      const arch = { arm64: 'aarch64', x64: 'x86_64' }[process.arch];
      if (!os || !arch || !target.startsWith(arch) || (os === 'windows' ? !target.includes('windows') : os === 'macos' ? !target.includes('darwin') : !target.includes('linux'))) throw new Error('Rust host does not match Node platform; build natively on the target platform');
      const executable = `bin/backend${os === 'windows' ? '.exe' : ''}`;
      manifest.platform = `${os}-${arch}`;
      manifest.runtime = 'native';
      manifest.backend.executables = { [`${arch}-${os}`]: executable };
      manifest.tools = JSON.parse(run(artifact, ['catalog'], root, true));
      if (!Array.isArray(manifest.tools)) throw new Error('catalog must return an array of tools');
      files.set(executable, fs.readFileSync(artifact));
      return `${os}-${arch}`;
    },
  },
  wasm: {
    check(root, manifest, files) {
      if (manifest.platform !== 'any' || manifest.runtime !== 'wasm') throw new Error('WASM packs must declare platform: "any" and runtime: "wasm"');
      if (manifest.implementations?.length) throw new Error('WASM packs must not declare implementations');
      const module = manifest.backend.module;
      if (typeof module !== 'string' || !module.endsWith('.wasm')) throw new Error('WASM pack backend.module must be a path ending in .wasm');
      const limits = manifest.backend.limits ?? {};
      const mem = limits.memory_mib ?? 64;
      const fuel = limits.fuel ?? 10000000;
      const timeout = limits.timeout_ms ?? 30000;
      if (!Number.isInteger(mem) || mem < 1 || mem > 256) throw new Error('WASM limits.memory_mib must be between 1 and 256');
      if (!Number.isInteger(fuel) || fuel < 1) throw new Error('WASM limits.fuel must be greater than 0');
      if (!Number.isInteger(timeout) || timeout < 1) throw new Error('WASM limits.timeout_ms must be greater than 0');
      const hasWasmSrc = fs.existsSync(path.join(root, 'wasm-src/Cargo.toml'));
      if (hasWasmSrc) {
        const cargo = fs.readFileSync(safeFile(root, 'wasm-src/Cargo.toml'), 'utf8');
        if (cargo.match(/^version\s*=\s*"([^"]+)"/m)?.[1] !== manifest.version) throw new Error('wasm-src/Cargo.toml version does not match manifest.json');
        safeFile(root, 'wasm-src/src/lib.rs');
      }
      if (!manifest.resources.includes(module)) throw new Error(`WASM module must be listed in resources: ${module}`);
      if (!hasWasmSrc) {
        safeFile(root, module);
        if (!files.has(module)) throw new Error(`WASM module must be listed in resources: ${module}`);
      }
    },
    build(root, manifest, files) {
      buildWasmSourceIfPresent(root, manifest);
      files.set(manifest.backend.module, fs.readFileSync(safeFile(root, manifest.backend.module)));
      return 'universal';
    },
  },
  none: {
    check(root, manifest) {
      if (manifest.implementations?.length) throw new Error('implementations requires backend');
    },
    build() {
      return 'universal';
    },
  },
};

export function checkProject(root, { requireWasmArtifact = false } = {}) {
  const manifest = readJson(root, 'manifest.json');
  assertIdentity(manifest.id);
  assertVersion(manifest.version);
  if (manifest.manifest_version !== 1 || !/^\^1\.(?:1|2)\.0$/.test(manifest.framework)) throw new Error('Template requires manifest_version=1 and framework=^1.2.0 (^1.1.0 compatible)');
  if (typeof manifest.name !== 'string' || !manifest.name.trim()) throw new Error('Missing pack name');
  if (!Array.isArray(manifest.resources) || !Array.isArray(manifest.skills)) throw new Error('resources and skills must be arrays');
  const kind = backendKind(manifest);
  checkManifestMetadata(manifest, kind);
  const files = new Map();
  for (const resource of manifest.resources) {
    if (['manifest.json', 'checksums.json', 'signature.json', 'receipt.json'].includes(resource)) throw new Error(`Reserved path cannot be used as a resource: ${resource}`);
    if (kind === 'wasm' && !requireWasmArtifact && resource === manifest.backend.module && fs.existsSync(path.join(root, 'wasm-src/Cargo.toml')) && !fs.existsSync(path.join(root, resource))) {
      continue;
    }
    files.set(resource, fs.readFileSync(safeFile(root, resource)));
  }
  for (const directory of manifest.skills) {
    collectDirectory(root, directory, files);
    const skills = [...files].filter(([name]) => name.startsWith(`${directory}/`) && name.endsWith('/SKILL.md'));
    if (!skills.length) throw new Error(`Skill directory is missing SKILL.md: ${directory}`);
    for (const [name, data] of skills) {
      const frontmatter = data.toString().match(/^---\r?\n([\s\S]+?)\r?\n---(?:\r?\n|$)/)?.[1];
      if (!frontmatter || !/^name:\s*\S.*$/m.test(frontmatter) || !/^description:\s*\S.*$/m.test(frontmatter)) throw new Error(`Skill is missing name/description: ${name}`);
    }
  }
  const mcp = readJson(root, 'mcp/servers.json');
  if (!Array.isArray(mcp)) throw new Error('mcp/servers.json must be an array');
  const ids = new Set();
  const elicitations = new Set(['auto', 'disabled', 'fallback_on_headless']);
  const authKinds = new Set(['none', 'bearer_static', 'external_account', 'mcp_oauth']);
  for (const server of mcp) {
    if (typeof server.id !== 'string' || !server.id.startsWith(`${manifest.id}.`) || ids.has(server.id)) throw new Error('MCP ID must be unique and start with the pack ID followed by a dot');
    ids.add(server.id);
    if (server.transport === 'http') {
      const url = new URL(server.url);
      if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password) throw new Error('MCP must use an HTTP(S) URL without embedded credentials');
      if (server.fallback_url !== undefined && server.fallback_url !== null) {
        const fb = new URL(server.fallback_url, url);
        if (!['http:', 'https:'].includes(fb.protocol) || fb.username || fb.password || fb.hash) throw new Error(`MCP ${server.id} fallback_url must be an HTTP(S) URL without credentials or fragment`);
      }
    } else if (server.transport === 'stdio') {
      if (!files.has(server.program)) throw new Error('stdio MCP program must be listed in resources');
      safeFile(root, server.program);
      if (server.args !== undefined && (!Array.isArray(server.args) || server.args.some(value => typeof value !== 'string'))) throw new Error('MCP args must be a string array');
    } else throw new Error('MCP transport only supports http or stdio');
    if (server.elicitation !== undefined && !elicitations.has(server.elicitation)) throw new Error(`MCP ${server.id} has invalid elicitation: ${server.elicitation}`);
    if (server.auth !== undefined && server.auth !== null && !authKinds.has(server.auth.kind)) throw new Error(`MCP ${server.id} has invalid auth.kind: ${server.auth.kind}`);
  }
  if (manifest.mcp?.length) throw new Error('Maintain MCP declarations only in mcp/servers.json and keep manifest.mcp empty');
  manifest.mcp = mcp;
  const { pageIds, widgetIds } = checkSurfaces(root, files, manifest, kind);
  checkAgents(root, files);
  checkAvatars(root, files);
  checkThemes(root, files, manifest);
  const navigation = readJson(root, 'tron/navigation.json');
  if (!files.has('tron/navigation.json')) throw new Error('tron/navigation.json must be listed in resources');
  checkNavigation(navigation, pageIds, widgetIds, manifest.id);
  BACKEND_HANDLERS[kind].check(root, manifest, files);
  return { manifest, files };
}
export function buildProject(root, requestedVersion = '') {
  const { manifest, files } = checkProject(root, { requireWasmArtifact: false });
  if (requestedVersion && requestedVersion !== manifest.version) throw new Error('VERSION must match manifest.json');
  const suffix = BACKEND_HANDLERS[backendKind(manifest)].build(root, manifest, files);
  files.set('manifest.json', Buffer.from(`${JSON.stringify(manifest, null, 2)}\n`));
  const bytes = archive(files);
  const output = path.join(root, 'output');
  if (fs.existsSync(output) && fs.lstatSync(output).isSymbolicLink()) throw new Error('output must not be a symbolic link');
  fs.mkdirSync(output, { recursive: true });
  const destination = path.join(output, `${manifest.id}-${manifest.version}-${suffix}.zip`);
  fs.writeFileSync(destination, bytes, { flag: 'wx' });
  console.log(`Generated ${destination}`);
  return destination;
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  try {
    const [command, ...extra] = process.argv.slice(2);
    if (extra.length) throw new Error('Extra arguments are not supported');
    if (command === 'check') { checkProject(process.cwd()); console.log('Capability pack static checks passed'); }
    else if (command === 'build') buildProject(process.cwd());
    else throw new Error('usage: node scripts/pack.mjs check|build');
  } catch (error) { console.error(`Error: ${error.message}`); process.exitCode = 1; }
}
