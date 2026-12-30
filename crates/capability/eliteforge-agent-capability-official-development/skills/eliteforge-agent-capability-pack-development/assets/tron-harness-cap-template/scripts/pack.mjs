import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { pathToFileURL } from 'node:url';
import { archive } from './archive.mjs';

export function assertIdentity(id) {
  if (typeof id !== 'string' || id.length > 48 || !/^[a-z][a-z0-9]*(?:[.-][a-z0-9]+)*$/.test(id)) {
    throw new Error('包 ID 需为 1–48 位小写字母、数字、点或连字符，以字母开头，分隔符不连续');
  }
}
export function assertVersion(version) {
  const number = '(?:0|[1-9][0-9]*)';
  if (typeof version !== 'string' || !new RegExp(`^${number}\\.${number}\\.${number}(?:-[0-9A-Za-z-]+(?:\\.[0-9A-Za-z-]+)*)?(?:\\+[0-9A-Za-z-]+(?:\\.[0-9A-Za-z-]+)*)?$`).test(version)) throw new Error('版本必须符合 SemVer');
  for (const part of (version.split('+')[0].split('-').slice(1).join('-') || '').split('.')) {
    if (/^0[0-9]+$/.test(part)) throw new Error('SemVer 预发布数字不能有前导零');
  }
}
export function safeFile(root, relative, directory = false) {
  if (typeof relative !== 'string' || !relative || /[\\:\x00-\x1f]/.test(relative)) throw new Error(`非法路径：${relative}`);
  const parts = relative.split('/');
  let current = root;
  for (const part of parts) {
    if (!part || part === '.' || part === '..' || /[. ]$/.test(part) || /^(con|prn|aux|nul|com[1-9]|lpt[1-9])(?:\.|$)/i.test(part)) throw new Error(`非法路径：${relative}`);
    current = path.join(current, part);
    if (fs.lstatSync(current).isSymbolicLink()) throw new Error(`不能包含符号链接：${relative}`);
  }
  const stat = fs.statSync(current);
  if (directory ? !stat.isDirectory() : !stat.isFile()) throw new Error(`路径类型不匹配：${relative}`);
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
  if (result.status !== 0) throw new Error(`${command} 执行失败（${result.status ?? result.signal}）`);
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
  if (typeof platform !== 'string') throw new Error(`非法 platform：${platform}`);
  const parts = platform.split('-');
  if (parts.length !== 2 || !['macos', 'windows', 'linux', 'wsl'].includes(parts[0]) || !['aarch64', 'x86_64'].includes(parts[1])) {
    throw new Error(`非法 platform：${platform}（期望 any 或 <macos|windows|linux|wsl>-<aarch64|x86_64>）`);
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
  throw new Error(`未知的 backend.kind：${kind}`);
}

function checkManifestMetadata(manifest, kind) {
  const hasPlatform = manifest.platform !== undefined && manifest.platform !== null;
  const hasRuntime = manifest.runtime !== undefined && manifest.runtime !== null;
  if (hasPlatform !== hasRuntime) throw new Error('platform 与 runtime 必须同时出现或同时省略');
  if (hasPlatform) {
    validatePlatform(manifest.platform);
    if (!['declarative', 'wasm', 'native'].includes(manifest.runtime)) throw new Error(`未知的 runtime：${manifest.runtime}`);
    if (manifest.runtime === 'declarative') {
      if (manifest.platform !== 'any' || kind !== 'none') throw new Error('declarative 能力包必须声明 platform: "any" 且不能有 backend');
      if (manifest.implementations?.length) throw new Error('declarative 能力包不能声明 implementations');
    } else if (manifest.runtime === 'wasm') {
      if (manifest.platform !== 'any' || kind !== 'wasm') throw new Error('wasm 能力包必须声明 platform: "any" 且 backend.kind 为 "wasm"');
    } else if (manifest.platform === 'any' || kind !== 'native') {
      throw new Error('native 能力包必须声明具体 platform 且 backend.kind 为 "native"');
    }
  }
  if (manifest.description !== undefined && manifest.description !== null) {
    if (typeof manifest.description !== 'object' || Array.isArray(manifest.description)) throw new Error('manifest.description 必须是 locale 对象');
    for (const [locale, text] of Object.entries(manifest.description)) {
      if (typeof text !== 'string') throw new Error(`manifest.description.${locale} 必须是字符串`);
    }
  }
  if (manifest.category !== undefined && manifest.category !== null) {
    if (typeof manifest.category !== 'string' || !manifest.category.trim()) throw new Error('manifest.category 必须是非空字符串');
  }
  if (manifest.config_schema !== undefined && manifest.config_schema !== null) {
    if (typeof manifest.config_schema !== 'object' || Array.isArray(manifest.config_schema)) throw new Error('manifest.config_schema 必须是 JSON 对象');
  }
  if (manifest.http_tools !== undefined) {
    if (!Array.isArray(manifest.http_tools)) throw new Error('manifest.http_tools 必须是数组');
    const seen = new Set();
    const methods = new Set(['GET', 'POST', 'PUT', 'PATCH', 'DELETE']);
    for (const tool of manifest.http_tools) {
      if (!tool || typeof tool !== 'object' || Array.isArray(tool)) throw new Error('http_tools 条目必须是对象');
      if (typeof tool.id !== 'string' || !tool.id.trim() || seen.has(tool.id)) throw new Error(`http_tools.id 非法或重复：${tool.id}`);
      seen.add(tool.id);
      if (typeof tool.name !== 'string' || !tool.name.trim()) throw new Error(`http_tools ${tool.id} 缺少 name`);
      if (!methods.has(tool.method)) throw new Error(`http_tools ${tool.id} 的 method 非法：${tool.method}`);
      const urlTemplate = tool.urlTemplate ?? tool.url_template;
      if (typeof urlTemplate !== 'string' || !urlTemplate.startsWith('https://')) throw new Error(`http_tools ${tool.id} 的 urlTemplate 必须使用 https://`);
      const allowedHosts = tool.allowedHosts ?? tool.allowed_hosts;
      if (!Array.isArray(allowedHosts) || !allowedHosts.length || allowedHosts.some(h => typeof h !== 'string' || !h.trim() || h.includes('*'))) {
        throw new Error(`http_tools ${tool.id} 的 allowedHosts 必须是非空精确主机名数组`);
      }
      const opKind = tool.operationKind ?? tool.operation_kind;
      if (opKind !== undefined && !['query', 'command'].includes(opKind)) throw new Error(`http_tools ${tool.id} 的 operationKind 只能是 query 或 command`);
      if (tool.method !== 'GET' && opKind === undefined) throw new Error(`http_tools ${tool.id} 的非 GET 请求必须显式声明 operationKind`);
    }
  }
}

function checkNavigation(navigation, pageIds, widgetIds, packId) {
  if (navigation.version !== 1) throw new Error('导航声明版本必须为 1');
  const domains = new Set(), menus = new Map();
  const menuTypes = new Set(['Group', 'PackPage', 'ExternalLink', 'Widget']);
  for (const [kind, entries] of [['domains', navigation.domains], ['menus', navigation.menus]]) {
    if (!Array.isArray(entries)) throw new Error(`navigation.${kind} 必须是数组`);
    for (const entry of entries) {
      const codes = kind === 'domains' ? domains : menus;
      if (typeof entry.code !== 'string' || !/^[A-Z0-9_]{1,64}$/.test(entry.code) || codes.has(entry.code)) throw new Error(`导航编码非法或重复：${entry.code}`);
      for (const locale of ['zh-CN', 'en-US']) if (typeof entry.name?.[locale] !== 'string' || !entry.name[locale].trim()) throw new Error(`导航名称缺少 ${locale}：${entry.code}`);
      if (kind === 'domains') {
        if (entry.mainAgentPrompt !== undefined && entry.mainAgentPrompt !== null) {
          const prompt = entry.mainAgentPrompt;
          if (!prompt || typeof prompt !== 'object' || Array.isArray(prompt)) throw new Error(`领域 ${entry.code} 的 mainAgentPrompt 必须是对象`);
          if (prompt.mode !== undefined && !['Append', 'Override'].includes(prompt.mode)) throw new Error(`领域 ${entry.code} 的 mainAgentPrompt.mode 只支持 Append 或 Override`);
          if (typeof prompt.content !== 'string' || !prompt.content.trim() || Buffer.byteLength(prompt.content, 'utf8') > 65536) {
            throw new Error(`领域 ${entry.code} 的 mainAgentPrompt.content 必须非空且不超过 65536 字节`);
          }
        }
        domains.add(entry.code);
      } else {
        if (!menuTypes.has(entry.menuType)) throw new Error(`导航菜单类型非法：${entry.code}（${entry.menuType}）`);
        menus.set(entry.code, entry);
      }
    }
  }
  for (const menu of menus.values()) {
    if (menu.menuType === 'Group') {
      if (menu.pageCode != null || menu.url != null) throw new Error(`Group 菜单不能填写 pageCode 或 url：${menu.code}`);
      continue;
    }
    if (menu.menuType === 'PackPage') {
      if (menu.url != null || typeof menu.pageCode !== 'string' || !pageIds.has(menu.pageCode)) throw new Error(`PackPage 菜单引用未知页面：${menu.pageCode}`);
      continue;
    }
    if (menu.menuType === 'ExternalLink') {
      if (menu.pageCode != null || !isHttpUrl(menu.url)) throw new Error(`ExternalLink 菜单必须填写 http(s) URL：${menu.code}`);
      continue;
    }
    const prefix = `pack:${packId}/`;
    if (menu.url != null || typeof menu.pageCode !== 'string' || !menu.pageCode.startsWith(prefix)) throw new Error(`Widget 菜单必须使用 pack:${packId}/<surfaceId>：${menu.code}`);
    const widgetId = menu.pageCode.slice(prefix.length);
    if (!widgetId || widgetId.includes('/') || !widgetIds.has(widgetId)) throw new Error(`Widget 菜单引用未知的 sidebar.widget surface：${menu.pageCode}`);
  }
  if (!navigation.layouts || Array.isArray(navigation.layouts) || typeof navigation.layouts !== 'object') throw new Error('navigation.layouts 必须是对象');
  for (const [domain, layout] of Object.entries(navigation.layouts)) {
    if (!domains.has(domain) || !Array.isArray(layout)) throw new Error(`布局领域不存在或布局格式错误：${domain}`);
    const items = new Map(), positions = new Set();
    for (const item of layout) {
      if (!menus.has(item.menuCode) || items.has(item.menuCode)) throw new Error(`布局菜单不存在或重复：${item.menuCode}`);
      if (!Number.isSafeInteger(item.position) || item.position < 0) throw new Error('菜单 position 必须为非负整数');
      const position = JSON.stringify([item.parentMenuCode ?? null, item.position]);
      if (positions.has(position)) throw new Error('同一父节点下的菜单 position 不能重复');
      positions.add(position);
      items.set(item.menuCode, item);
    }
    for (const item of items.values()) {
      const visited = new Set([item.menuCode]);
      let parent = item.parentMenuCode;
      while (parent !== undefined && parent !== null) {
        if (visited.has(parent) || !items.has(parent) || menus.get(parent)?.menuType !== 'Group') throw new Error(`父菜单不存在、不是 Group 或形成循环：${parent}`);
        visited.add(parent);
        parent = items.get(parent).parentMenuCode;
      }
    }
  }
}

/** Validate `tron/agents.json` when the pack declares dedicated agents. */
function checkAgents(root, files) {
  if (!fs.existsSync(path.join(root, 'tron/agents.json'))) return;
  if (!files.has('tron/agents.json')) throw new Error('tron/agents.json 必须列入 resources');
  if (files.get('tron/agents.json').length > 256 * 1024) throw new Error('tron/agents.json 不得超过 256 KiB');
  const agents = readJson(root, 'tron/agents.json');
  if (!agents || typeof agents !== 'object' || Array.isArray(agents)) throw new Error('tron/agents.json 必须是对象');
  for (const key of Object.keys(agents)) if (!['version', 'isolatePackCapabilities', 'agents'].includes(key)) throw new Error(`tron/agents.json 存在未知字段：${key}`);
  const agentList = agents.agents === undefined ? [] : agents.agents;
  if (agents.version !== 1 || !Array.isArray(agentList) || agentList.length > 8) throw new Error('agents 声明版本或数量不符合约定');
  if (agents.isolatePackCapabilities !== undefined && typeof agents.isolatePackCapabilities !== 'boolean') throw new Error('isolatePackCapabilities 必须是布尔值');
  const codes = new Set();
  const agentFields = new Set(['code', 'name', 'description', 'rolePrompt', 'groupName', 'bindPackTools', 'bindPackMcp', 'bindPackSkills']);
  const checkLocalizedText = (value, limit, label) => {
    if (typeof value !== 'string' || !value.trim()) throw new Error(`${label} 缺失或为空`);
    if ([...value.trim()].length > limit) throw new Error(`${label} 超过 ${limit} 个字符`);
    if (/[\u0000-\u001f\u007f-\u009f]/.test(value)) throw new Error(`${label} 不能包含控制字符`);
  };
  for (const agent of agentList) {
    if (!agent || typeof agent !== 'object' || Array.isArray(agent)) throw new Error('专属 Agent 声明必须是对象');
    for (const key of Object.keys(agent)) if (!agentFields.has(key)) throw new Error(`专属 Agent 存在未知字段：${key}`);
    if (typeof agent?.code !== 'string' || !/^[a-z0-9_-]{1,32}$/.test(agent.code) || codes.has(agent.code)) throw new Error('专属 Agent code 非法或重复');
    codes.add(agent.code);
    if (!agent.name || typeof agent.name !== 'object' || Array.isArray(agent.name)) throw new Error(`专属 Agent ${agent.code} 缺少名称对象`);
    for (const [locale, text] of Object.entries(agent.name)) if (typeof text !== 'string') throw new Error(`专属 Agent ${agent.code} 的 ${locale} 名称必须是字符串`);
    for (const locale of ['zh-CN', 'en-US']) checkLocalizedText(agent.name[locale], 100, `专属 Agent ${agent.code} 的 ${locale} 名称`);
    if (agent.description !== undefined) {
      if (!agent.description || typeof agent.description !== 'object' || Array.isArray(agent.description)) throw new Error(`专属 Agent ${agent.code} 的 description 必须是对象`);
      for (const [locale, text] of Object.entries(agent.description)) if (typeof text !== 'string') throw new Error(`专属 Agent ${agent.code} 的 ${locale} 描述必须是字符串`);
      if (Object.keys(agent.description).length) {
        for (const locale of ['zh-CN', 'en-US']) checkLocalizedText(agent.description[locale], 200, `专属 Agent ${agent.code} 的 ${locale} 描述`);
      }
    }
    if (typeof agent.rolePrompt !== 'string' || !agent.rolePrompt.trim()) throw new Error(`专属 Agent ${agent.code} 缺少 rolePrompt`);
    if (Buffer.byteLength(agent.rolePrompt, 'utf8') > 65536) throw new Error(`专属 Agent ${agent.code} 的 rolePrompt 超过 65536 字节`);
    if (agent.groupName !== undefined && agent.groupName !== null) {
      if (typeof agent.groupName !== 'string' || [...agent.groupName.trim()].length > 60 || /[\u0000-\u001f\u007f-\u009f]/.test(agent.groupName.trim())) throw new Error(`专属 Agent ${agent.code} 的 groupName 必须是不超过 60 个字符的单行文本`);
    }
    for (const field of ['bindPackTools', 'bindPackMcp', 'bindPackSkills']) if (agent[field] !== undefined && typeof agent[field] !== 'boolean') throw new Error(`专属 Agent ${agent.code} 的 ${field} 必须是布尔值`);
  }
}

/** Validate `tron/avatars.json` mirroring Tron's `host_avatars.rs`. */
function checkAvatars(root, files) {
  if (!fs.existsSync(path.join(root, 'tron/avatars.json'))) return;
  if (!files.has('tron/avatars.json')) throw new Error('tron/avatars.json 必须列入 resources');
  if (files.get('tron/avatars.json').length > 256 * 1024) throw new Error('tron/avatars.json 不得超过 256 KiB');
  const data = readJson(root, 'tron/avatars.json');
  if (!data || typeof data !== 'object' || Array.isArray(data)) throw new Error('tron/avatars.json 必须是对象');
  for (const key of Object.keys(data)) if (!['version', 'avatars'].includes(key)) throw new Error(`tron/avatars.json 存在未知字段：${key}`);
  const list = data.avatars === undefined ? [] : data.avatars;
  if (data.version !== 1 || !Array.isArray(list) || list.length > 64) throw new Error('avatars 声明版本或数量不符合约定（最多 64 个）');
  const ids = new Set();
  const avatarFields = new Set(['id', 'label', 'file', 'pixelated']);
  const imageExts = new Set(['.png', '.jpg', '.jpeg', '.gif', '.webp', '.svg', '.ico']);
  for (const avatar of list) {
    if (!avatar || typeof avatar !== 'object' || Array.isArray(avatar)) throw new Error('头像声明必须是对象');
    for (const key of Object.keys(avatar)) if (!avatarFields.has(key)) throw new Error(`头像声明存在未知字段：${key}`);
    if (typeof avatar.id !== 'string' || !/^[a-z0-9][a-z0-9_-]{0,31}$/.test(avatar.id) || ids.has(avatar.id)) throw new Error(`头像 id 非法或重复：${avatar.id}`);
    ids.add(avatar.id);
    if (!avatar.label || typeof avatar.label !== 'object' || Array.isArray(avatar.label)) throw new Error(`头像 ${avatar.id} 缺少 label 对象`);
    for (const [locale, text] of Object.entries(avatar.label)) {
      if (!locale.trim() || [...locale.trim()].length > 32 || /[\u0000-\u001f\u007f-\u009f]/.test(locale)) throw new Error(`头像 ${avatar.id} 的 locale 非法：${locale}`);
      if (typeof text !== 'string' || !text.trim() || [...text.trim()].length > 60 || /[\u0000-\u001f\u007f-\u009f]/.test(text)) throw new Error(`头像 ${avatar.id} 的 ${locale} label 必须是不超过 60 个字符的单行非空文本`);
    }
    for (const locale of ['zh-CN', 'en-US']) if (!avatar.label[locale]?.trim()) throw new Error(`头像 ${avatar.id} 缺少 ${locale} label`);
    if (typeof avatar.file !== 'string' || !imageExts.has(path.extname(avatar.file).toLowerCase())) throw new Error(`头像 ${avatar.id} 的图片类型不受支持：${avatar.file}`);
    safeFile(root, avatar.file);
    if (!files.has(avatar.file)) throw new Error(`头像 ${avatar.id} 文件必须列入 manifest.resources：${avatar.file}`);
    if (files.get(avatar.file).length > 2 * 1024 * 1024) throw new Error(`头像 ${avatar.id} 文件不得超过 2 MiB`);
    if (avatar.pixelated !== undefined && typeof avatar.pixelated !== 'boolean') throw new Error(`头像 ${avatar.id} 的 pixelated 必须是布尔值`);
  }
}

/** Validate `tron/surfaces.json` and return the page/widget surface ids. */
function checkSurfaces(root, files, manifest, kind) {
  const surfaces = readJson(root, 'tron/surfaces.json');
  if (!files.has('tron/surfaces.json')) throw new Error('tron/surfaces.json 必须列入 resources');
  if (surfaces.version !== 1 || !Array.isArray(surfaces.surfaces) || surfaces.surfaces.length > 32) throw new Error('插槽声明版本或数量不符合约定');
  const slots = new Set(['page', 'sidebar.widget', 'topbar.action', 'right-panel.tab', 'bottom-panel.tab', 'shell.overlay', 'workspace.home', 'settings.page', 'chat.composer.action', 'chat.tool-card', 'chat.message.action']);
  const scopes = new Set(['global', 'chat', 'topic', 'task']);
  const messageRoles = new Set(['user', 'assistant']);
  const surfaceIds = new Set();
  const pageIds = new Set();
  const widgetIds = new Set();
  let hasNativeSurface = false;
  for (const surface of surfaces.surfaces) {
    if (!surface || typeof surface !== 'object' || Array.isArray(surface)) throw new Error('surface 必须是对象');
    if (typeof surface.id !== 'string' || !/^[A-Za-z0-9_-]{1,64}$/.test(surface.id) || surfaceIds.has(surface.id)) throw new Error('surface ID 非法或重复');
    surfaceIds.add(surface.id);
    if (!slots.has(surface.slot)) throw new Error(`surface ${surface.id} 的 slot 非法：${surface.slot}`);
    for (const locale of ['zh-CN', 'en-US']) if (typeof surface.title?.[locale] !== 'string' || !surface.title[locale].trim()) throw new Error(`surface ${surface.id} 缺少非空 ${locale} 标题`);
    if (surface.icon !== undefined && surface.icon !== null && (typeof surface.icon !== 'string' || !surface.icon.trim())) throw new Error(`surface ${surface.id} 的 icon 必须是非空字符串`);
    const mode = surface.mode === undefined ? 'native' : surface.mode;
    if (!['native', 'iframe'].includes(mode)) throw new Error(`surface ${surface.id} 的 mode 只支持 native 或 iframe`);
    if (mode === 'iframe' && surface.slot !== 'page') throw new Error(`surface ${surface.id}: iframe 只能用于 page 插槽`);
    if (surface.slot === 'page') pageIds.add(surface.id);
    if (surface.slot === 'sidebar.widget') widgetIds.add(surface.id);
    if (mode === 'iframe') {
      if (typeof surface.entry !== 'string' || !surface.entry) throw new Error(`iframe surface ${surface.id} 必须声明自己的 entry`);
      if (!surface.entry.endsWith('.html')) throw new Error(`iframe surface ${surface.id} 的 entry 必须是以 .html 结尾的 HTML 文件`);
      if (!surface.entry.startsWith('ui/')) throw new Error(`iframe surface ${surface.id} 的 entry 必须位于 ui/ 下`);
      safeFile(root, surface.entry);
      if (!files.has(surface.entry)) throw new Error(`iframe 入口必须列入 resources：${surface.entry}`);
    } else {
      if (surface.entry !== undefined && surface.entry !== null) throw new Error(`native surface ${surface.id} 不能声明 entry（entry 仅用于 iframe）`);
      hasNativeSurface = true;
    }
    if (surface.order !== undefined && !Number.isSafeInteger(surface.order)) throw new Error(`surface ${surface.id} 的 order 必须是整数`);
    if (surface.keepAlive !== undefined && typeof surface.keepAlive !== 'boolean') throw new Error(`surface ${surface.id} 的 keepAlive 必须是布尔值`);
    if (surface.placement !== undefined && !['actions', 'addon'].includes(surface.placement)) throw new Error(`surface ${surface.id} 的 placement 只支持 actions 或 addon`);
    if (surface.scopes !== undefined && (!Array.isArray(surface.scopes) || surface.scopes.some(value => !scopes.has(value)))) throw new Error(`surface ${surface.id} 的 scopes 只能是 global/chat/topic/task`);
    if (surface.matchTools !== undefined) {
      if (surface.slot !== 'chat.tool-card') throw new Error(`surface ${surface.id}: matchTools 只能用于 chat.tool-card`);
      if (!Array.isArray(surface.matchTools) || !surface.matchTools.length || surface.matchTools.some(value => typeof value !== 'string' || !value.trim())) throw new Error(`surface ${surface.id} 的 matchTools 必须是非空字符串数组`);
    }
    if (surface.messageRoles !== undefined) {
      if (surface.slot !== 'chat.message.action') throw new Error(`surface ${surface.id}: messageRoles 只能用于 chat.message.action`);
      if (!Array.isArray(surface.messageRoles) || !surface.messageRoles.length || surface.messageRoles.some(value => !messageRoles.has(value))) throw new Error(`surface ${surface.id} 的 messageRoles 只能是 user/assistant`);
    }
  }
  if (surfaces.permissions !== undefined && !Array.isArray(surfaces.permissions)) throw new Error('surfaces.permissions 必须是字符串数组');
  const declaredPermissions = new Set((manifest.permissions ?? []).map(value => typeof value === 'string' ? value.trim() : value));
  const seenPermissions = new Set();
  for (const raw of surfaces.permissions ?? []) {
    if (typeof raw !== 'string' || !raw.trim()) throw new Error('surfaces.permissions 的每一项都必须是非空字符串');
    const permission = raw.trim();
    if (permission.length > 128 || !/^(?:tools\.call|backend\.call|agent\.read|host\.[a-z0-9_-]+(?:\.[a-z0-9_-]+)*)$/.test(permission)) throw new Error(`未知的界面权限：${permission}`);
    if (seenPermissions.has(permission)) throw new Error(`surfaces.permissions 存在重复权限：${permission}`);
    seenPermissions.add(permission);
    if (!declaredPermissions.has(permission)) throw new Error(`surfaces.permissions 中的 ${permission} 必须同时列入 manifest.permissions`);
  }
  if (hasNativeSurface || (surfaces.entry !== undefined && surfaces.entry !== null)) {
    if (typeof surfaces.entry !== 'string' || !surfaces.entry.endsWith('.js')) throw new Error('原生插槽需要以 .js 结尾的顶层 entry');
    if (!surfaces.entry.startsWith('ui/')) throw new Error('原生入口必须位于 ui/ 下');
    safeFile(root, surfaces.entry);
    if (!files.has(surfaces.entry)) throw new Error(`原生入口必须列入 resources：${surfaces.entry}`);
    if (files.get(surfaces.entry).length > 4 * 1024 * 1024) throw new Error('原生入口不得超过 4 MiB');
  }
  if (surfaces.style !== undefined && surfaces.style !== null) {
    if (typeof surfaces.style !== 'string' || !surfaces.style.endsWith('.css')) throw new Error('style 必须是以 .css 结尾的路径');
    if (!surfaces.style.startsWith('ui/')) throw new Error('style 必须位于 ui/ 下');
    safeFile(root, surfaces.style);
    if (!files.has(surfaces.style)) throw new Error(`style 必须列入 resources：${surfaces.style}`);
    if (files.get(surfaces.style).length > 1024 * 1024) throw new Error('style 不得超过 1 MiB');
  }
  const assetFiles = [...files].filter(([name]) => name.startsWith('ui/'));
  if (assetFiles.reduce((total, [, data]) => total + data.length, 0) > 16 * 1024 * 1024) throw new Error('界面静态资源总计不得超过 16 MiB');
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
  if (kind !== 'native') for (const surface of surfaces.surfaces) for (const tool of surface.matchTools ?? []) if (!toolOwned(tool)) throw new Error(`surface ${surface.id} 的 matchTools 引用不属于本包的工具：${tool}`);
  return { pageIds, widgetIds };
}

function buildWasmSourceIfPresent(root, manifest) {
  const cargoPath = path.join(root, 'wasm-src/Cargo.toml');
  if (!fs.existsSync(cargoPath)) return;
  const cwd = path.join(root, 'wasm-src');
  const cargo = fs.readFileSync(cargoPath, 'utf8');
  if (cargo.match(/^version\s*=\s*"([^"]+)"/m)?.[1] !== manifest.version) throw new Error('wasm-src/Cargo.toml 与 manifest.json 版本不一致');
  const pkgName = cargo.match(/^name\s*=\s*"([^"]+)"/m)?.[1];
  if (!pkgName) throw new Error('wasm-src/Cargo.toml 缺少 package.name');
  if (!fs.existsSync(path.join(cwd, 'Cargo.lock'))) run('cargo', ['generate-lockfile'], cwd);
  const output = run('cargo', ['build', '--locked', '--release', '--target', 'wasm32-wasip2', '--message-format=json-render-diagnostics'], cwd, true);
  const artifact = output.split('\n').filter(Boolean).map(line => JSON.parse(line)).findLast(message =>
    message.reason === 'compiler-artifact' && message.target?.name === pkgName.replaceAll('-', '_') && message.filenames?.some(f => f.endsWith('.wasm')),
  )?.filenames?.find(f => f.endsWith('.wasm'));
  if (!artifact) throw new Error('Cargo 未返回 wasm32-wasip2 产物');
  const target = path.join(root, manifest.backend.module);
  fs.mkdirSync(path.dirname(target), { recursive: true });
  fs.copyFileSync(artifact, target);
}

const BACKEND_HANDLERS = {
  native: {
    check(root, manifest) {
      const cargo = fs.readFileSync(safeFile(root, 'native/Cargo.toml'), 'utf8');
      if (cargo.match(/^version\s*=\s*"([^"]+)"/m)?.[1] !== manifest.version) throw new Error('native/Cargo.toml 与 manifest.json 版本不一致');
      safeFile(root, 'native/src/main.rs');
      if (!manifest.implementations?.length) throw new Error('原生入口需要 implementations');
    },
    build(root, manifest, files) {
      const cwd = path.join(root, 'native');
      if (!fs.existsSync(path.join(cwd, 'Cargo.lock'))) run('cargo', ['generate-lockfile'], cwd);
      const target = run('rustc', ['-vV'], cwd, true).match(/^host: (.+)$/m)?.[1];
      if (!target) throw new Error('无法读取 rustc host');
      const output = run('cargo', ['build', '--locked', '--release', '--target', target, '--message-format=json-render-diagnostics'], cwd, true);
      const artifact = output.split('\n').filter(Boolean).map(line => JSON.parse(line)).findLast(message => message.reason === 'compiler-artifact' && message.target?.name === 'capability-backend' && message.executable)?.executable;
      if (!artifact) throw new Error('Cargo 未返回 capability-backend 程序');
      const os = { darwin: 'macos', linux: 'linux', win32: 'windows' }[process.platform];
      const arch = { arm64: 'aarch64', x64: 'x86_64' }[process.arch];
      if (!os || !arch || !target.startsWith(arch) || (os === 'windows' ? !target.includes('windows') : os === 'macos' ? !target.includes('darwin') : !target.includes('linux'))) throw new Error('Rust host 与 Node 平台不匹配，请在目标平台原生构建');
      const executable = `bin/backend${os === 'windows' ? '.exe' : ''}`;
      manifest.platform = `${os}-${arch}`;
      manifest.runtime = 'native';
      manifest.backend.executables = { [`${arch}-${os}`]: executable };
      manifest.tools = JSON.parse(run(artifact, ['catalog'], root, true));
      if (!Array.isArray(manifest.tools)) throw new Error('catalog 必须返回工具数组');
      files.set(executable, fs.readFileSync(artifact));
      return `${os}-${arch}`;
    },
  },
  wasm: {
    check(root, manifest, files) {
      if (manifest.platform !== 'any' || manifest.runtime !== 'wasm') throw new Error('WASM 能力包必须声明 platform: "any" 与 runtime: "wasm"');
      if (manifest.implementations?.length) throw new Error('WASM 能力包不能声明 implementations');
      const module = manifest.backend.module;
      if (typeof module !== 'string' || !module.endsWith('.wasm')) throw new Error('WASM 能力包的 backend.module 必须是以 .wasm 结尾的路径');
      const limits = manifest.backend.limits ?? {};
      const mem = limits.memory_mib ?? 64;
      const fuel = limits.fuel ?? 10000000;
      const timeout = limits.timeout_ms ?? 30000;
      if (!Number.isInteger(mem) || mem < 1 || mem > 256) throw new Error('WASM limits.memory_mib 必须在 1–256 之间');
      if (!Number.isInteger(fuel) || fuel < 1) throw new Error('WASM limits.fuel 必须大于 0');
      if (!Number.isInteger(timeout) || timeout < 1) throw new Error('WASM limits.timeout_ms 必须大于 0');
      const hasWasmSrc = fs.existsSync(path.join(root, 'wasm-src/Cargo.toml'));
      if (hasWasmSrc) {
        const cargo = fs.readFileSync(safeFile(root, 'wasm-src/Cargo.toml'), 'utf8');
        if (cargo.match(/^version\s*=\s*"([^"]+)"/m)?.[1] !== manifest.version) throw new Error('wasm-src/Cargo.toml 与 manifest.json 版本不一致');
        safeFile(root, 'wasm-src/src/lib.rs');
      }
      if (!manifest.resources.includes(module)) throw new Error(`WASM 模块必须列入 resources：${module}`);
      if (!hasWasmSrc) {
        safeFile(root, module);
        if (!files.has(module)) throw new Error(`WASM 模块必须列入 resources：${module}`);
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
      if (manifest.implementations?.length) throw new Error('implementations 需要 backend');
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
  if (manifest.manifest_version !== 1 || !/^\^1\.(?:1|2)\.0$/.test(manifest.framework)) throw new Error('模板需要 manifest_version=1、framework=^1.2.0（兼容 ^1.1.0）');
  if (typeof manifest.name !== 'string' || !manifest.name.trim()) throw new Error('缺少包名称');
  if (!Array.isArray(manifest.resources) || !Array.isArray(manifest.skills)) throw new Error('resources 和 skills 必须是数组');
  const kind = backendKind(manifest);
  checkManifestMetadata(manifest, kind);
  const files = new Map();
  for (const resource of manifest.resources) {
    if (['manifest.json', 'checksums.json', 'signature.json', 'receipt.json'].includes(resource)) throw new Error(`保留路径不能作为资源：${resource}`);
    if (kind === 'wasm' && !requireWasmArtifact && resource === manifest.backend.module && fs.existsSync(path.join(root, 'wasm-src/Cargo.toml')) && !fs.existsSync(path.join(root, resource))) {
      continue;
    }
    files.set(resource, fs.readFileSync(safeFile(root, resource)));
  }
  for (const directory of manifest.skills) {
    collectDirectory(root, directory, files);
    const skills = [...files].filter(([name]) => name.startsWith(`${directory}/`) && name.endsWith('/SKILL.md'));
    if (!skills.length) throw new Error(`技能目录缺少 SKILL.md：${directory}`);
    for (const [name, data] of skills) {
      const frontmatter = data.toString().match(/^---\r?\n([\s\S]+?)\r?\n---(?:\r?\n|$)/)?.[1];
      if (!frontmatter || !/^name:\s*\S.*$/m.test(frontmatter) || !/^description:\s*\S.*$/m.test(frontmatter)) throw new Error(`技能缺少 name/description：${name}`);
    }
  }
  const mcp = readJson(root, 'mcp/servers.json');
  if (!Array.isArray(mcp)) throw new Error('mcp/servers.json 必须是数组');
  const ids = new Set();
  const elicitations = new Set(['auto', 'disabled', 'fallback_on_headless']);
  const authKinds = new Set(['none', 'bearer_static', 'external_account', 'mcp_oauth']);
  for (const server of mcp) {
    if (typeof server.id !== 'string' || !server.id.startsWith(`${manifest.id}.`) || ids.has(server.id)) throw new Error('MCP ID 必须唯一并以包 ID 加点开头');
    ids.add(server.id);
    if (server.transport === 'http') {
      const url = new URL(server.url);
      if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password) throw new Error('MCP 必须使用无内嵌凭据的 HTTP(S) URL');
      if (server.fallback_url !== undefined && server.fallback_url !== null) {
        const fb = new URL(server.fallback_url, url);
        if (!['http:', 'https:'].includes(fb.protocol) || fb.username || fb.password || fb.hash) throw new Error(`MCP ${server.id} 的 fallback_url 必须是无凭据和 fragment 的 HTTP(S) URL`);
      }
    } else if (server.transport === 'stdio') {
      if (!files.has(server.program)) throw new Error('stdio MCP 程序必须列入 resources');
      safeFile(root, server.program);
      if (server.args !== undefined && (!Array.isArray(server.args) || server.args.some(value => typeof value !== 'string'))) throw new Error('MCP args 必须是字符串数组');
    } else throw new Error('MCP transport 只支持 http 或 stdio');
    if (server.elicitation !== undefined && !elicitations.has(server.elicitation)) throw new Error(`MCP ${server.id} 的 elicitation 非法：${server.elicitation}`);
    if (server.auth !== undefined && server.auth !== null && !authKinds.has(server.auth.kind)) throw new Error(`MCP ${server.id} 的 auth.kind 非法：${server.auth.kind}`);
  }
  if (manifest.mcp?.length) throw new Error('请统一在 mcp/servers.json 维护 MCP 声明，manifest.mcp 保持空数组');
  manifest.mcp = mcp;
  const { pageIds, widgetIds } = checkSurfaces(root, files, manifest, kind);
  checkAgents(root, files);
  checkAvatars(root, files);
  const navigation = readJson(root, 'tron/navigation.json');
  if (!files.has('tron/navigation.json')) throw new Error('tron/navigation.json 必须列入 resources');
  checkNavigation(navigation, pageIds, widgetIds, manifest.id);
  BACKEND_HANDLERS[kind].check(root, manifest, files);
  return { manifest, files };
}
export function buildProject(root, requestedVersion = '') {
  const { manifest, files } = checkProject(root, { requireWasmArtifact: false });
  if (requestedVersion && requestedVersion !== manifest.version) throw new Error('VERSION 必须与 manifest.json 一致');
  const suffix = BACKEND_HANDLERS[backendKind(manifest)].build(root, manifest, files);
  files.set('manifest.json', Buffer.from(`${JSON.stringify(manifest, null, 2)}\n`));
  const bytes = archive(files);
  const output = path.join(root, 'output');
  if (fs.existsSync(output) && fs.lstatSync(output).isSymbolicLink()) throw new Error('output 不能是符号链接');
  fs.mkdirSync(output, { recursive: true });
  const destination = path.join(output, `${manifest.id}-${manifest.version}-${suffix}.zip`);
  fs.writeFileSync(destination, bytes, { flag: 'wx' });
  console.log(`已生成 ${destination}`);
  return destination;
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  try {
    const [command, ...extra] = process.argv.slice(2);
    if (extra.length) throw new Error('不支持额外参数');
    if (command === 'check') { checkProject(process.cwd()); console.log('能力包静态校验通过'); }
    else if (command === 'build') buildProject(process.cwd());
    else throw new Error('usage: node scripts/pack.mjs check|build');
  } catch (error) { console.error(`错误：${error.message}`); process.exitCode = 1; }
}
