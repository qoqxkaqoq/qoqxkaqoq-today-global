#!/usr/bin/env node
/**
 * 打包 Agent2API 提供商 WASM 包。
 *
 * 用法：
 *   node scripts/pack.mjs [root] [--skip-build] [--out <dir>]
 *
 * 每个提供商位于 providers/<provider>/，默认打包仓库根目录插件。
 * 产物为 dist/{id}-{version}-wasm32-unknown-unknown.zip 及同名 .sha256。
 */

import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import {
  existsSync,
  lstatSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  realpathSync,
  writeFileSync,
} from 'node:fs'
import { basename, dirname, extname, isAbsolute, join, relative, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'
import { TextDecoder } from 'node:util'
import { deflateRawSync } from 'node:zlib'
import process from 'node:process'

const HERE = dirname(fileURLToPath(import.meta.url))
const REPO_ROOT = resolve(HERE, '..')
const TARGET = 'wasm32-unknown-unknown'
const WASM_LIMIT = 16 * 1024 * 1024
const ZIP_LIMIT = 24 * 1024 * 1024
const IMAGE_EXTS = new Set(['.png', '.webp', '.jpg', '.jpeg', '.svg'])
const PACKAGES = {
  root: REPO_ROOT,
}
const SEMVER = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-((?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*))?(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$/
const UTF8_STRICT = new TextDecoder('utf-8', { fatal: true })

function fail(message) {
  throw new Error(message)
}

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

function usage() {
  console.log('用法: node scripts/pack.mjs [root] [--skip-build] [--out <目录>]')
}

function parseArgs(argv) {
  let provider = null
  let skipBuild = false
  let out = null
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index]
    if (arg === '--help' || arg === '-h') {
      usage()
      process.exit(0)
    }
    if (arg === '--skip-build') {
      skipBuild = true
      continue
    }
    if (arg === '--out') {
      if (index + 1 >= argv.length) fail('--out 缺少目录参数')
      if (out !== null) fail('--out 只能指定一次')
      out = argv[++index]
      if (!out) fail('--out 缺少目录参数')
      continue
    }
    if (arg.startsWith('--out=')) {
      if (out !== null) fail('--out 只能指定一次')
      out = arg.slice('--out='.length)
      if (!out) fail('--out 缺少目录参数')
      continue
    }
    if (arg.startsWith('-')) fail(`未知参数：${arg}`)
    if (provider !== null) fail(`只能指定一个包（已指定 ${provider}，又遇到 ${arg}）`)
    if (!Object.prototype.hasOwnProperty.call(PACKAGES, arg)) {
      fail(`未知的包：${arg}（可选：root）`)
    }
    provider = arg
  }
  provider ??= 'root'
  return {
    provider,
    skipBuild,
    out: out === null ? join(REPO_ROOT, 'dist') : resolve(process.cwd(), out),
  }
}

function decodeUtf8(bytes, label) {
  try {
    return UTF8_STRICT.decode(bytes)
  } catch {
    fail(`${label} 不是合法的 UTF-8`)
  }
}

function parseJsonBytes(bytes, label) {
  const text = decodeUtf8(bytes, label).replace(/^\uFEFF/, '')
  let value
  try {
    value = JSON.parse(text)
  } catch (error) {
    fail(`${label} 不是合法 JSON：${error.message}`)
  }
  if (!isPlainObject(value)) fail(`${label} 必须是 JSON 对象`)
  return value
}

function readRegularFile(file, label) {
  let stat
  try {
    stat = lstatSync(file)
  } catch {
    fail(`${label} 不存在：${file}`)
  }
  if (stat.isSymbolicLink() || !stat.isFile()) {
    fail(`${label} 必须是普通文件：${file}`)
  }
  try {
    return readFileSync(file)
  } catch (error) {
    fail(`无法读取 ${label}（${file}）：${error.message}`)
  }
}

function validateZipPath(name, label) {
  if (typeof name !== 'string' || name.length === 0) fail(`${label} 不能为空`)
  if (name.length > 512) fail(`${label} 过长：${name}`)
  if (/[\x00-\x1f\x7f]/.test(name)) fail(`${label} 包含控制字符：${JSON.stringify(name)}`)
  if (name.includes('\\')) fail(`${label} 不能包含反斜杠：${name}`)
  if (name.includes(':')) fail(`${label} 不能包含冒号或盘符：${name}`)
  if (name.startsWith('/')) fail(`${label} 不能是绝对路径：${name}`)
  if (name.endsWith('/')) fail(`${label} 不能以 / 结尾：${name}`)
  if (/[*?"<>|]/.test(name)) fail(`${label} 包含非法字符：${name}`)
  const parts = name.split('/')
  if (parts.length > 32) fail(`${label} 目录层级过深：${name}`)
  for (const part of parts) {
    if (!part || part === '.' || part === '..') fail(`${label} 不能包含空路径段、. 或 ..：${name}`)
    if (part.length > 240) fail(`${label} 路径段过长：${name}`)
    if (part.endsWith('.') || part.endsWith(' ')) fail(`${label} 路径段不能以点或空格结尾：${name}`)
    const stem = part.split('.')[0].trimEnd().toUpperCase()
    if (/^(CON|PRN|AUX|NUL|CONIN\$|CONOUT\$)$/.test(stem) || /^(COM|LPT)[1-9]$/.test(stem)) {
      fail(`${label} 包含 Windows 保留文件名：${name}`)
    }
  }
  return name
}

function isUiPath(name) {
  return name.split('/')[0].toLowerCase() === 'ui'
}

function isImagePath(name) {
  return IMAGE_EXTS.has(extname(name).toLowerCase())
}

function isTextData(data) {
  if (data.includes(0)) return false
  try {
    UTF8_STRICT.decode(data)
    return true
  } catch {
    return false
  }
}

function validateOrigin(origin, label) {
  if (typeof origin !== 'string' || origin.length === 0) fail(`${label} 必须是非空字符串`)
  if (origin !== origin.trim() || /[\x00-\x20\x7f]/.test(origin)) {
    fail(`${label} 不能包含空白或控制字符：${JSON.stringify(origin)}`)
  }
  if (origin.includes('*')) fail(`${label} 禁止通配符：${origin}`)
  if (!origin.startsWith('https://')) fail(`${label} 必须是 https:// 来源：${origin}`)
  let url
  try {
    url = new URL(origin)
  } catch {
    fail(`${label} 不是合法的 HTTPS 来源：${origin}`)
  }
  if (
    url.protocol !== 'https:' ||
    !url.hostname ||
    url.username ||
    url.password ||
    url.search ||
    url.hash ||
    url.pathname !== '/' ||
    url.origin !== origin
  ) {
    fail(
      `${label} 必须是精确的 HTTPS 来源（不允许通配符、账号密码、路径、查询、片段或非规范写法）：${origin}`,
    )
  }
  return origin
}

function validatePackManifest(pack, label = 'pack.json') {
  if (!isPlainObject(pack)) fail(`${label} 必须是 JSON 对象`)
  if (Object.prototype.hasOwnProperty.call(pack, 'ui')) {
    fail(`${label} 不允许声明 ui 字段（WASM 包不能携带 UI）`)
  }
  if (pack.protocol !== 1) {
    fail(`${label} 的 protocol 必须为 1（实际：${JSON.stringify(pack.protocol)}）`)
  }
  if (
    typeof pack.id !== 'string' ||
    pack.id.length === 0 ||
    pack.id.length > 64 ||
    !/^[a-z0-9][a-z0-9-]*$/.test(pack.id)
  ) {
    fail(`${label} 的 id 必须是 1–64 位小写字母、数字或连字符，且以字母或数字开头`)
  }
  if (typeof pack.version !== 'string' || pack.version.length > 128 || !SEMVER.test(pack.version)) {
    fail(`${label} 的 version 必须是合法的语义化版本（实际：${JSON.stringify(pack.version)}）`)
  }
  if (!Array.isArray(pack.providers) || pack.providers.length !== 1) {
    fail(`${label} 必须且只能声明一个 provider（providers 必须是单元素数组）`)
  }
  const provider = pack.providers[0]
  if (!isPlainObject(provider)) fail(`${label} 的 providers[0] 必须是对象`)
  if (
    typeof provider.id !== 'string' ||
    provider.id.length === 0 ||
    provider.id.length > 64 ||
    /[\x00-\x1f\x7f]/.test(provider.id)
  ) {
    fail(`${label} 的 providers[0].id 必须是非空字符串（不超过 64 字符）`)
  }
  if (typeof provider.label !== 'string' || provider.label.trim().length === 0) {
    fail(`${label} 的 providers[0].label 必须是非空字符串`)
  }
  if (Object.prototype.hasOwnProperty.call(provider, 'order') && !Number.isInteger(provider.order)) {
    fail(`${label} 的 providers[0].order 必须是整数`)
  }
  if (
    Object.prototype.hasOwnProperty.call(provider, 'default_enabled') &&
    typeof provider.default_enabled !== 'boolean'
  ) {
    fail(`${label} 的 providers[0].default_enabled 必须是布尔值`)
  }
  if (!isPlainObject(pack.entry)) fail(`${label} 的 entry 必须是对象`)
  const entryKeys = Object.keys(pack.entry)
  if (entryKeys.length !== 1 || entryKeys[0] !== TARGET) {
    fail(`${label} 的 entry 必须只包含 ${TARGET} 一项`)
  }
  const entry = pack.entry[TARGET]
  validateZipPath(entry, `${label} 的 entry.${TARGET}`)
  if (!entry.endsWith('.wasm') || basename(entry) === '.wasm') {
    fail(`${label} 的 entry.${TARGET} 必须指向 .wasm 文件：${entry}`)
  }
  if (isUiPath(entry)) fail(`${label} 的 entry 不能位于 ui 目录：${entry}`)
  if (typeof pack.icons !== 'string' || pack.icons.length === 0) {
    fail(`${label} 的 icons 必须是非空相对目录名`)
  }
  validateZipPath(pack.icons, `${label} 的 icons`)
  const iconsTop = pack.icons.split('/')[0].toLowerCase()
  if (['ui', 'licenses', 'pack.json', 'wasm.json'].includes(iconsTop)) {
    fail(`${label} 的 icons 不能使用保留目录：${pack.icons}`)
  }
  if (entry === pack.icons || entry.startsWith(`${pack.icons}/`)) {
    fail(`${label} 的 entry 不能放在 icons 目录内：${entry}`)
  }
  if (entry.split('/')[0].toLowerCase() === 'licenses') {
    fail(`${label} 的 entry 不能放在 licenses 目录内：${entry}`)
  }
  for (const field of ['name', 'description', 'homepage']) {
    if (Object.prototype.hasOwnProperty.call(pack, field) && typeof pack[field] !== 'string') {
      fail(`${label} 的 ${field} 必须是字符串`)
    }
  }
  return {
    id: pack.id,
    version: pack.version,
    provider: provider.id,
    entry,
    icons: pack.icons,
  }
}

function validateWasmManifest(wasm, label = 'wasm.json') {
  if (!isPlainObject(wasm)) fail(`${label} 必须是 JSON 对象`)
  if (wasm.abi !== 1) fail(`${label} 的 abi 必须为 1（实际：${JSON.stringify(wasm.abi)}）`)
  if (!Array.isArray(wasm.origins)) fail(`${label} 的 origins 必须是数组`)
  for (let index = 0; index < wasm.origins.length; index += 1) {
    validateOrigin(wasm.origins[index], `${label} 的 origins[${index}]`)
  }
  if (!Number.isInteger(wasm.memory_mib) || wasm.memory_mib < 8 || wasm.memory_mib > 256) {
    fail(`${label} 的 memory_mib 必须是 8–256 之间的整数（实际：${JSON.stringify(wasm.memory_mib)}）`)
  }
  if (
    Object.prototype.hasOwnProperty.call(wasm, 'concurrency') &&
    (!Number.isInteger(wasm.concurrency) || wasm.concurrency < 1 || wasm.concurrency > 4096)
  ) {
    fail(`${label} 的 concurrency 必须是 1–4096 之间的整数`)
  }
  if (
    Object.prototype.hasOwnProperty.call(wasm, 'verified') &&
    typeof wasm.verified !== 'boolean'
  ) {
    fail(`${label} 的 verified 必须是布尔值`)
  }
  if (
    Object.prototype.hasOwnProperty.call(wasm, 'requires') &&
    (!Array.isArray(wasm.requires) || wasm.requires.some(item => typeof item !== 'string'))
  ) {
    fail(`${label} 的 requires 必须是字符串数组`)
  }
  return { origins: [...wasm.origins], memory: wasm.memory_mib }
}

function stripTomlComment(line) {
  let result = ''
  let quote = null
  for (let index = 0; index < line.length; index += 1) {
    const char = line[index]
    if (quote !== null) {
      result += char
      if (quote === '"' && char === '\\' && index + 1 < line.length) {
        result += line[index + 1]
        index += 1
        continue
      }
      if (char === quote) quote = null
      continue
    }
    if (char === '#') break
    result += char
    if (char === '"' || char === "'") quote = char
  }
  return result
}

function parseTomlString(raw) {
  const value = raw.trim()
  if (value.startsWith("'")) {
    const end = value.indexOf("'", 1)
    return end > 0 ? value.slice(1, end) : null
  }
  if (value.startsWith('"')) {
    let result = ''
    for (let index = 1; index < value.length; index += 1) {
      const char = value[index]
      if (char === '"') return result
      if (char === '\\') {
        index += 1
        if (index >= value.length) return null
        const escaped = value[index]
        const map = { n: '\n', r: '\r', t: '\t', '\\': '\\', '"': '"', "'": "'" }
        if (Object.prototype.hasOwnProperty.call(map, escaped)) {
          result += map[escaped]
        } else if (escaped === 'u' && index + 4 < value.length) {
          const hex = value.slice(index + 1, index + 5)
          if (!/^[0-9a-fA-F]{4}$/.test(hex)) return null
          result += String.fromCharCode(Number.parseInt(hex, 16))
          index += 4
        } else {
          result += escaped
        }
        continue
      }
      result += char
    }
  }
  return null
}

function parseCargoManifest(file) {
  if (!existsSync(file)) return null
  let text
  try {
    text = readFileSync(file, 'utf8').replace(/^\uFEFF/, '')
  } catch (error) {
    fail(`无法读取 Cargo.toml（${file}）：${error.message}`)
  }
  const info = { hasWorkspace: false, packageName: null, packageVersion: null, packageWorkspace: null, libName: null }
  let section = ''
  for (const rawLine of text.split(/\r?\n/)) {
    const line = stripTomlComment(rawLine).trim()
    if (!line) continue
    const header = /^\[([^\]]+)\]$/.exec(line)
    if (header) {
      section = header[1].trim()
      if (section === 'workspace') info.hasWorkspace = true
      continue
    }
    const equals = line.indexOf('=')
    if (equals < 0) continue
    const key = line.slice(0, equals).trim()
    const value = parseTomlString(line.slice(equals + 1))
    if (value === null) continue
    if (section === 'package' && key === 'name') info.packageName = value
    if (section === 'package' && key === 'version') info.packageVersion = value
    if (section === 'package' && key === 'workspace') info.packageWorkspace = value
    if (section === 'lib' && key === 'name') info.libName = value
  }
  return info
}

function findWorkspaceRoot(pkgRoot, cargoInfo) {
  if (cargoInfo?.packageWorkspace) {
    let candidate = resolve(pkgRoot, cargoInfo.packageWorkspace)
    if (basename(candidate).toLowerCase() === 'cargo.toml') candidate = dirname(candidate)
    if (!existsSync(join(candidate, 'Cargo.toml'))) {
      fail(`Cargo.toml 声明的 workspace 不存在：${cargoInfo.packageWorkspace}`)
    }
    return candidate
  }
  let current = resolve(pkgRoot)
  const stop = resolve(REPO_ROOT)
  while (true) {
    const info =
      current === resolve(pkgRoot) ? cargoInfo : parseCargoManifest(join(current, 'Cargo.toml'))
    if (info?.hasWorkspace) return current
    if (current === stop) break
    const parent = dirname(current)
    if (parent === current) break
    // 只在仓库根以内查找，避免误用仓库外层的 Cargo workspace。
    const rel = relative(stop, parent)
    if (rel === '..' || rel.startsWith(`..${sep}`) || isAbsolute(rel)) break
    current = parent
  }
  return resolve(pkgRoot)
}

function resolveBuildContext(pkgRoot, packId, packVersion) {
  const cargoFile = join(pkgRoot, 'Cargo.toml')
  const cargoInfo = parseCargoManifest(cargoFile)
  if (cargoInfo?.packageName && cargoInfo.packageName !== packId) {
    fail(
      `Cargo.toml 的 package.name（${cargoInfo.packageName}）必须与 pack.json 的 id（${packId}）一致`,
    )
  }
  if (cargoInfo?.packageVersion && cargoInfo.packageVersion !== packVersion) {
    fail(
      `Cargo.toml 的 package.version（${cargoInfo.packageVersion}）必须与 pack.json 的 version（${packVersion}）一致`,
    )
  }
  const crateName = cargoInfo?.libName || cargoInfo?.packageName || packId
  const workspaceRoot = findWorkspaceRoot(pkgRoot, cargoInfo)
  const envTarget = process.env.CARGO_TARGET_DIR
  const targetDir =
    envTarget !== undefined && envTarget !== ''
      ? resolve(workspaceRoot, envTarget)
      : join(workspaceRoot, 'target')
  const wasmName = `${crateName.replace(/-/g, '_')}.wasm`
  return {
    cargoFile,
    workspaceRoot,
    targetDir,
    wasmFile: join(targetDir, TARGET, 'release', wasmName),
    wasmName,
  }
}

function withinRoot(rootReal, path) {
  let real
  try {
    real = realpathSync(path)
  } catch {
    return false
  }
  const rel = relative(rootReal, real)
  return rel === '' || (rel !== '..' && !rel.startsWith(`..${sep}`) && !isAbsolute(rel))
}

function hasUiRoot(pkgRoot) {
  let entries
  try {
    entries = readdirSync(pkgRoot, { withFileTypes: true })
  } catch (error) {
    fail(`无法读取包根目录（${pkgRoot}）：${error.message}`)
  }
  if (entries.some(entry => entry.name.toLowerCase() === 'ui')) {
    fail('包根目录不能包含 UI（ui）文件或目录')
  }
}

function collectIcons(pkgRoot, icons, rootReal) {
  const dir = join(pkgRoot, ...icons.split('/'))
  let stat
  try {
    stat = lstatSync(dir)
  } catch {
    fail(`icons 目录不存在：${icons}`)
  }
  if (stat.isSymbolicLink() || !stat.isDirectory()) {
    fail(`icons 必须是包内普通目录：${icons}`)
  }
  if (!withinRoot(rootReal, dir)) fail(`icons 目录不能指向包外：${icons}`)
  const files = []
  const walk = current => {
    let entries
    try {
      entries = readdirSync(current, { withFileTypes: true })
    } catch (error) {
      fail(`无法读取图标目录（${current}）：${error.message}`)
    }
    entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))
    for (const item of entries) {
      const full = join(current, item.name)
      if (item.isSymbolicLink()) fail(`图标目录不能包含符号链接：${item.name}`)
      if (item.isDirectory()) {
        walk(full)
        continue
      }
      if (!item.isFile()) fail(`图标目录不能包含非普通文件：${item.name}`)
      if (!isImagePath(item.name)) continue
      const name = relative(pkgRoot, full).split(sep).join('/')
      validateZipPath(name, `图标文件 ${name}`)
      if (isUiPath(name)) fail(`图标文件不能位于 ui 目录：${name}`)
      files.push({ name, data: readRegularFile(full, `图标 ${name}`) })
    }
  }
  walk(dir)
  if (files.length === 0) {
    fail(`icons 目录中没有受支持的图片（png/webp/jpg/jpeg/svg）：${icons}`)
  }
  files.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))
  return files
}

function collectLicenses(pkgRoot, rootReal) {
  const dir = join(pkgRoot, 'licenses')
  let stat
  try {
    stat = lstatSync(dir)
  } catch (error) {
    if (error?.code === 'ENOENT') return []
    fail(`无法读取 licenses 目录：${error.message}`)
  }
  if (stat.isSymbolicLink() || !stat.isDirectory()) {
    fail('licenses 必须是包内普通目录')
  }
  if (!withinRoot(rootReal, dir)) fail('licenses 目录不能指向包外')
  const files = []
  const walk = current => {
    let entries
    try {
      entries = readdirSync(current, { withFileTypes: true })
    } catch (error) {
      fail(`无法读取 licenses 目录（${current}）：${error.message}`)
    }
    entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))
    for (const item of entries) {
      const full = join(current, item.name)
      if (item.isSymbolicLink()) fail(`licenses 不能包含符号链接：${item.name}`)
      if (item.isDirectory()) {
        walk(full)
        continue
      }
      if (!item.isFile()) fail(`licenses 不能包含非普通文件：${item.name}`)
      const name = relative(pkgRoot, full).split(sep).join('/')
      validateZipPath(name, `许可文件 ${name}`)
      const data = readRegularFile(full, `许可文件 ${name}`)
      if (!isTextData(data)) fail(`licenses 下只能包含 UTF-8 文本文件：${name}`)
      files.push({ name, data })
    }
  }
  walk(dir)
  files.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))
  return files
}

function collectEntries(packInfo, packBytes, wasmBytes, moduleBytes, iconFiles, licenseFiles) {
  const entries = [
    { name: 'pack.json', data: packBytes },
    { name: 'wasm.json', data: wasmBytes },
    { name: packInfo.entry, data: moduleBytes },
    ...iconFiles,
    ...licenseFiles,
  ]
  const seen = new Map()
  for (const entry of entries) {
    validateZipPath(entry.name, `ZIP 条目 ${entry.name}`)
    if (isUiPath(entry.name)) fail(`ZIP 不能包含 UI 文件：${entry.name}`)
    const key = entry.name.toLowerCase()
    if (seen.has(key)) {
      fail(`ZIP 内文件路径重复或大小写冲突：${seen.get(key)} / ${entry.name}`)
    }
    seen.set(key, entry.name)
  }
  return entries
}

const CRC_TABLE = (() => {
  const table = new Uint32Array(256)
  for (let index = 0; index < 256; index += 1) {
    let value = index
    for (let bit = 0; bit < 8; bit += 1) {
      value = value & 1 ? 0xedb88320 ^ (value >>> 1) : value >>> 1
    }
    table[index] = value >>> 0
  }
  return table
})()

function crc32(buffer) {
  let crc = 0xffffffff
  for (let index = 0; index < buffer.length; index += 1) {
    crc = CRC_TABLE[(crc ^ buffer[index]) & 0xff] ^ (crc >>> 8)
  }
  return (crc ^ 0xffffffff) >>> 0
}

const DOS_TIME = 0
// 1980-01-01，固定时间戳保证同一输入得到完全相同的 ZIP 字节。
const DOS_DATE = 0x0021

function writeZip(entries) {
  if (entries.length > 0xffff) fail('ZIP 条目数量超过上限')
  const chunks = []
  const central = []
  let offset = 0
  for (const entry of entries) {
    const name = Buffer.from(entry.name, 'utf8')
    const data = entry.data
    const compressed = deflateRawSync(data, { level: 9 })
    const crc = crc32(data)
    if (
      name.length > 0xffff ||
      compressed.length > 0xffffffff ||
      data.length > 0xffffffff ||
      offset > 0xffffffff
    ) {
      fail(`ZIP 条目过大：${entry.name}`)
    }
    const local = Buffer.alloc(30)
    local.writeUInt32LE(0x04034b50, 0)
    local.writeUInt16LE(20, 4)
    local.writeUInt16LE(0x0800, 6) // UTF-8 文件名
    local.writeUInt16LE(8, 8) // deflate
    local.writeUInt16LE(DOS_TIME, 10)
    local.writeUInt16LE(DOS_DATE, 12)
    local.writeUInt32LE(crc, 14)
    local.writeUInt32LE(compressed.length, 18)
    local.writeUInt32LE(data.length, 22)
    local.writeUInt16LE(name.length, 26)
    local.writeUInt16LE(0, 28)
    chunks.push(local, name, compressed)
    central.push({
      name,
      crc,
      compressed: compressed.length,
      size: data.length,
      offset,
    })
    offset += local.length + name.length + compressed.length
  }
  const centralOffset = offset
  for (const entry of central) {
    const header = Buffer.alloc(46)
    header.writeUInt32LE(0x02014b50, 0)
    header.writeUInt16LE((3 << 8) | 20, 4) // Unix, ZIP 2.0
    header.writeUInt16LE(20, 6)
    header.writeUInt16LE(0x0800, 8)
    header.writeUInt16LE(8, 10)
    header.writeUInt16LE(DOS_TIME, 12)
    header.writeUInt16LE(DOS_DATE, 14)
    header.writeUInt32LE(entry.crc, 16)
    header.writeUInt32LE(entry.compressed, 20)
    header.writeUInt32LE(entry.size, 24)
    header.writeUInt16LE(entry.name.length, 28)
    header.writeUInt16LE(0, 30)
    header.writeUInt16LE(0, 32)
    header.writeUInt16LE(0, 34)
    header.writeUInt16LE(0, 36)
    header.writeUInt32LE((0o100644 << 16) >>> 0, 38)
    header.writeUInt32LE(entry.offset, 42)
    chunks.push(header, entry.name)
    offset += header.length + entry.name.length
  }
  const centralSize = offset - centralOffset
  const eocd = Buffer.alloc(22)
  eocd.writeUInt32LE(0x06054b50, 0)
  eocd.writeUInt16LE(0, 4)
  eocd.writeUInt16LE(0, 6)
  eocd.writeUInt16LE(central.length, 8)
  eocd.writeUInt16LE(central.length, 10)
  eocd.writeUInt32LE(centralSize, 12)
  eocd.writeUInt32LE(centralOffset, 16)
  eocd.writeUInt16LE(0, 20)
  chunks.push(eocd)
  return Buffer.concat(chunks)
}

function main() {
  const options = parseArgs(process.argv.slice(2))
  const pkgRoot = PACKAGES[options.provider]
  console.log(`打包 ${options.provider}（包根：${pkgRoot}）`)

  let rootReal
  try {
    rootReal = realpathSync(pkgRoot)
  } catch {
    fail(`包根目录不存在：${pkgRoot}`)
  }

  const packBytes = readRegularFile(join(pkgRoot, 'pack.json'), 'pack.json')
  const wasmManifestBytes = readRegularFile(join(pkgRoot, 'wasm.json'), 'wasm.json')
  const packInfo = validatePackManifest(parseJsonBytes(packBytes, 'pack.json'), 'pack.json')
  const wasmInfo = validateWasmManifest(
    parseJsonBytes(wasmManifestBytes, 'wasm.json'),
    'wasm.json',
  )
  console.log(
    `[OK] 清单：id=${packInfo.id} version=${packInfo.version} provider=${packInfo.provider} ` +
      `memory=${wasmInfo.memory}MiB origins=${wasmInfo.origins.length}`,
  )

  hasUiRoot(pkgRoot)
  const context = resolveBuildContext(pkgRoot, packInfo.id, packInfo.version)

  if (!options.skipBuild) {
    if (!existsSync(context.cargoFile)) fail(`缺少 Cargo.toml：${context.cargoFile}`)
    const cargo = process.env.CARGO || 'cargo'
    console.log(
      `[构建] ${cargo} build --release --target ${TARGET} --locked --manifest-path ${context.cargoFile}`,
    )
    // 相对 CARGO_TARGET_DIR 以 workspace 根为基准解析后，再以绝对路径传给 cargo，
    // 避免 cargo 按当前 cwd（国际版包根）解释相对路径而与产物查找位置不一致。
    const buildEnv =
      process.env.CARGO_TARGET_DIR !== undefined && process.env.CARGO_TARGET_DIR !== ''
        ? { ...process.env, CARGO_TARGET_DIR: context.targetDir }
        : process.env
    try {
      execFileSync(
        cargo,
        [
          'build',
          '--release',
          '--target',
          TARGET,
          '--locked',
          '--manifest-path',
          context.cargoFile,
        ],
        { cwd: pkgRoot, stdio: 'inherit', env: buildEnv },
      )
    } catch (error) {
      const suffix = error?.status !== undefined && error?.status !== null
        ? `（退出码 ${error.status}）`
        : `：${error.message}`
      fail(`cargo build 失败${suffix}`)
    }
  } else {
    console.log('[跳过] --skip-build，不执行 cargo build')
  }

  const moduleBytes = readRegularFile(context.wasmFile, `WASM 产物（${context.wasmName}）`)
  if (moduleBytes.length > WASM_LIMIT) {
    fail(`WASM 产物超过 16 MiB：${moduleBytes.length} 字节`)
  }
  if (
    moduleBytes.length < 4 ||
    moduleBytes[0] !== 0x00 ||
    moduleBytes[1] !== 0x61 ||
    moduleBytes[2] !== 0x73 ||
    moduleBytes[3] !== 0x6d
  ) {
    fail(`WASM 产物 magic 无效（应以 \\0asm 开头）：${context.wasmFile}`)
  }
  console.log(
    `[OK] WASM：${context.wasmFile}（${moduleBytes.length} 字节，target=${context.targetDir}）`,
  )

  const iconFiles = collectIcons(pkgRoot, packInfo.icons, rootReal)
  const licenseFiles = collectLicenses(pkgRoot, rootReal)
  const entries = collectEntries(
    packInfo,
    packBytes,
    wasmManifestBytes,
    moduleBytes,
    iconFiles,
    licenseFiles,
  )
  const zip = writeZip(entries)
  if (zip.length > ZIP_LIMIT) fail(`ZIP 超过 24 MiB：${zip.length} 字节`)

  const zipName = `${packInfo.id}-${packInfo.version}-${TARGET}.zip`
  const zipPath = join(options.out, zipName)
  const sha256 = createHash('sha256').update(zip).digest('hex')
  try {
    mkdirSync(options.out, { recursive: true })
    writeFileSync(zipPath, zip)
    writeFileSync(`${zipPath}.sha256`, `${sha256}  ${zipName}\n`)
  } catch (error) {
    fail(`写入产物失败：${error.message}`)
  }

  console.log(`[OK] ZIP：${zipPath}（${zip.length} 字节，${entries.length} 个文件）`)
  for (const entry of entries) {
    console.log(`      - ${entry.name} (${entry.data.length} 字节)`)
  }
  console.log(`[OK] SHA-256：${sha256}`)
  console.log(`已生成：${zipPath}`)
  console.log(`已生成：${zipPath}.sha256`)
}

try {
  main()
} catch (error) {
  console.error(`错误：${error?.message ?? error}`)
  process.exitCode = 1
}
