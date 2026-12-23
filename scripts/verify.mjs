#!/usr/bin/env node
/**
 * 校验 Agent2API 提供商 WASM ZIP 包。
 *
 * 用法：
 *   node scripts/verify.mjs <zip>
 *
 * 零第三方依赖：自行解析 ZIP 中央目录/本地文件头，校验 CRC32、清单、
 * 文件集合、WASM magic、imports/exports，以及同目录的 .sha256。
 */

import { createHash } from 'node:crypto'
import { existsSync, lstatSync, readFileSync } from 'node:fs'
import { basename, extname, resolve } from 'node:path'
import { TextDecoder } from 'node:util'
import { inflateRawSync } from 'node:zlib'
import process from 'node:process'

const TARGET = 'wasm32-unknown-unknown'
const WASM_LIMIT = 16 * 1024 * 1024
const ZIP_LIMIT = 24 * 1024 * 1024
const WASM_JSON_LIMIT = 32 * 1024
const MAX_TOTAL_UNCOMPRESSED = 64 * 1024 * 1024
const IMAGE_EXTS = new Set(['.png', '.webp', '.jpg', '.jpeg', '.svg'])
const REQUIRED_EXPORTS = ['a2a_abi_version', 'a2a_alloc', 'a2a_call', 'a2a_message_limit']
const WASM_MAGIC = Buffer.from([0x00, 0x61, 0x73, 0x6d])
const SEMVER = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-((?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*))?(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$/
const UTF8_STRICT = new TextDecoder('utf-8', { fatal: true })

function fail(message) {
  throw new Error(message)
}

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

function usage() {
  console.log('用法: node scripts/verify.mjs <zip>')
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

// ---------------------------------------------------------------------------
// ZIP 解析
// ---------------------------------------------------------------------------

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

function hex8(value) {
  return (value >>> 0).toString(16).padStart(8, '0')
}

function readU16(buf, offset, label) {
  if (offset < 0 || offset + 2 > buf.length) fail(`ZIP ${label} 越界`)
  return buf.readUInt16LE(offset)
}

function readU32(buf, offset, label) {
  if (offset < 0 || offset + 4 > buf.length) fail(`ZIP ${label} 越界`)
  return buf.readUInt32LE(offset)
}

function findEocd(buf) {
  if (buf.length < 22) fail('不是有效的 ZIP：文件小于 22 字节')
  const min = Math.max(0, buf.length - 65_557)
  let found = -1
  for (let offset = buf.length - 22; offset >= min; offset -= 1) {
    if (buf.readUInt32LE(offset) !== 0x06054b50) continue
    const commentLength = buf.readUInt16LE(offset + 20)
    if (offset + 22 + commentLength !== buf.length) continue
    if (found !== -1) fail('ZIP 存在多个有效的中央目录结束记录')
    found = offset
  }
  if (found < 0) fail('找不到 ZIP 中央目录结束记录（EOCD）')
  return found
}

function parseZip(buf) {
  if (buf.length === 0) fail('ZIP 文件为空')
  if (buf.length > ZIP_LIMIT) fail(`ZIP 超过 24 MiB：${buf.length} 字节`)
  const eocd = findEocd(buf)
  const disk = readU16(buf, eocd + 4, 'EOCD')
  const centralDisk = readU16(buf, eocd + 6, 'EOCD')
  const diskEntries = readU16(buf, eocd + 8, 'EOCD')
  const count = readU16(buf, eocd + 10, 'EOCD')
  const centralSize = readU32(buf, eocd + 12, 'EOCD')
  const centralOffset = readU32(buf, eocd + 16, 'EOCD')
  if (disk !== 0 || centralDisk !== 0 || diskEntries !== count) {
    fail('不支持多磁盘 ZIP')
  }
  if (count === 0) fail('ZIP 不包含任何文件')
  if (count === 0xffff || centralSize === 0xffffffff || centralOffset === 0xffffffff) {
    fail('不支持 ZIP64 格式')
  }
  const centralEnd = centralOffset + centralSize
  if (centralEnd !== eocd) {
    fail('ZIP 中央目录位置或大小与 EOCD 不一致（可能存在前置/尾随数据）')
  }

  const entries = []
  const exactNames = new Map()
  const lowerNames = new Map()
  let totalUncompressed = 0
  let position = centralOffset

  for (let index = 0; index < count; index += 1) {
    if (position + 46 > centralEnd) fail('ZIP 中央目录被截断')
    if (readU32(buf, position, '中央目录') !== 0x02014b50) {
      fail('ZIP 中央目录签名无效')
    }
    const flags = readU16(buf, position + 8, '中央目录')
    const method = readU16(buf, position + 10, '中央目录')
    const crc = readU32(buf, position + 16, '中央目录')
    const compressedSize = readU32(buf, position + 20, '中央目录')
    const uncompressedSize = readU32(buf, position + 24, '中央目录')
    const nameLength = readU16(buf, position + 28, '中央目录')
    const extraLength = readU16(buf, position + 30, '中央目录')
    const commentLength = readU16(buf, position + 32, '中央目录')
    const diskStart = readU16(buf, position + 34, '中央目录')
    const externalAttrs = readU32(buf, position + 38, '中央目录')
    const localOffset = readU32(buf, position + 42, '中央目录')
    const next = position + 46 + nameLength + extraLength + commentLength
    if (next > centralEnd) fail('ZIP 中央目录条目越界')
    if ((flags & ~0x0806) !== 0) {
      fail(`ZIP 条目使用了不支持的标志位（加密、数据描述符或其他扩展）：0x${flags.toString(16)}`)
    }
    if (method !== 0 && method !== 8) {
      fail(`ZIP 条目使用了不支持的压缩方法：${method}（仅支持 store/deflate）`)
    }
    if (diskStart !== 0) fail('不支持多磁盘 ZIP 条目')
    if (
      compressedSize === 0xffffffff ||
      uncompressedSize === 0xffffffff ||
      localOffset === 0xffffffff
    ) {
      fail('不支持 ZIP64 条目')
    }
    const rawName = buf.subarray(position + 46, position + 46 + nameLength)
    const name = decodeUtf8(rawName, 'ZIP 条目名')
    const directory = name.endsWith('/')
    const pathName = directory ? name.slice(0, -1) : name
    validateZipPath(pathName, 'ZIP 条目名')
    if (isUiPath(pathName)) fail(`ZIP 不允许包含 UI 文件：${pathName}`)
    if (exactNames.has(name)) fail(`ZIP 存在重复条目：${name}`)
    const lower = name.toLowerCase()
    if (lowerNames.has(lower)) {
      fail(`ZIP 存在大小写冲突的重复条目：${lowerNames.get(lower)} / ${name}`)
    }
    exactNames.set(name, name)
    lowerNames.set(lower, name)
    const unixType = (externalAttrs >>> 16) & 0o170000
    if (unixType === 0o120000) fail(`ZIP 不允许符号链接条目：${name}`)
    if (unixType !== 0 && unixType !== (directory ? 0o040000 : 0o100000)) {
      fail(`ZIP 条目不是普通文件或目录：${name}`)
    }
    if (directory && uncompressedSize !== 0) {
      fail(`ZIP 目录条目不能包含数据：${name}`)
    }
    totalUncompressed += uncompressedSize
    if (totalUncompressed > MAX_TOTAL_UNCOMPRESSED) {
      fail(`ZIP 解压后总大小超过上限（${MAX_TOTAL_UNCOMPRESSED / 1024 / 1024} MiB）`)
    }
    entries.push({
      name,
      pathName,
      directory,
      rawName,
      flags,
      method,
      crc,
      compressedSize,
      uncompressedSize,
      localOffset,
      dataStart: 0,
      dataEnd: 0,
    })
    position = next
  }
  if (position !== centralEnd) fail('ZIP 中央目录末尾存在多余数据')

  // 本地文件头必须与中央目录逐项一致，且数据区必须连续、不重叠、无空洞。
  for (const entry of entries) {
    const offset = entry.localOffset
    if (offset + 30 > centralOffset) fail(`ZIP 本地文件头越界：${entry.name}`)
    if (readU32(buf, offset, '本地文件头') !== 0x04034b50) {
      fail(`ZIP 本地文件头签名无效：${entry.name}`)
    }
    const localFlags = readU16(buf, offset + 6, '本地文件头')
    const localMethod = readU16(buf, offset + 8, '本地文件头')
    const localCrc = readU32(buf, offset + 14, '本地文件头')
    const localCompressed = readU32(buf, offset + 18, '本地文件头')
    const localUncompressed = readU32(buf, offset + 22, '本地文件头')
    const localNameLength = readU16(buf, offset + 26, '本地文件头')
    const localExtraLength = readU16(buf, offset + 28, '本地文件头')
    if (
      localFlags !== entry.flags ||
      localMethod !== entry.method ||
      localCrc !== entry.crc ||
      localCompressed !== entry.compressedSize ||
      localUncompressed !== entry.uncompressedSize
    ) {
      fail(`ZIP 本地文件头与中央目录不一致：${entry.name}`)
    }
    const nameStart = offset + 30
    const extraStart = nameStart + localNameLength
    const dataStart = extraStart + localExtraLength
    if (dataStart > centralOffset) fail(`ZIP 本地文件头越界：${entry.name}`)
    if (!buf.subarray(nameStart, extraStart).equals(entry.rawName)) {
      fail(`ZIP 本地文件名与中央目录不一致：${entry.name}`)
    }
    const dataEnd = dataStart + entry.compressedSize
    if (dataEnd > centralOffset) fail(`ZIP 条目数据越界：${entry.name}`)
    entry.dataStart = dataStart
    entry.dataEnd = dataEnd
  }

  const sorted = [...entries].sort((a, b) => a.localOffset - b.localOffset)
  let cursor = 0
  for (const entry of sorted) {
    if (entry.localOffset !== cursor) {
      fail(
        entry.localOffset < cursor
          ? `ZIP 本地条目存在重叠：${entry.name}`
          : `ZIP 本地条目之间存在空洞或多余数据：${entry.name}`,
      )
    }
    cursor = entry.dataEnd
  }
  if (cursor !== centralOffset) {
    fail('ZIP 本地数据末尾与中央目录之间存在空洞或多余数据')
  }

  const files = new Map()
  const directories = new Set()
  for (const entry of entries) {
    if (entry.directory) {
      if (entry.uncompressedSize !== 0 || entry.crc !== 0) {
        fail(`ZIP 目录条目必须为空且 CRC 为 0：${entry.name}`)
      }
      if (entry.method === 0) {
        if (entry.compressedSize !== 0) fail(`ZIP store 目录条目不能包含数据：${entry.name}`)
      } else if (entry.compressedSize !== 0) {
        let data
        try {
          data = inflateRawSync(buf.subarray(entry.dataStart, entry.dataEnd), {
            maxOutputLength: 1,
          })
        } catch (error) {
          fail(`ZIP 目录条目 deflate 数据无效（${entry.name}）：${error.message}`)
        }
        if (data.length !== 0) fail(`ZIP 目录条目解压后必须为空：${entry.name}`)
      }
      directories.add(entry.pathName)
      continue
    }
    const raw = buf.subarray(entry.dataStart, entry.dataEnd)
    let data
    if (entry.method === 0) {
      if (entry.compressedSize !== entry.uncompressedSize) {
        fail(`ZIP store 条目压缩前后大小不一致：${entry.name}`)
      }
      data = Buffer.from(raw)
    } else {
      try {
        data = inflateRawSync(raw, { maxOutputLength: entry.uncompressedSize + 1 })
      } catch (error) {
        fail(`ZIP deflate 条目解压失败（${entry.name}）：${error.message}`)
      }
      if (data.length !== entry.uncompressedSize) {
        fail(`ZIP 条目解压后大小不符：${entry.name}`)
      }
    }
    const actual = crc32(data)
    if (actual !== entry.crc) {
      fail(
        `ZIP 条目 CRC32 校验失败：${entry.name}（期望 ${hex8(entry.crc)}，实际 ${hex8(actual)}）`,
      )
    }
    files.set(entry.name, data)
  }

  return { entries, files, directories }
}

// ---------------------------------------------------------------------------
// WASM 解析（仅解析 imports/exports，自行处理 LEB128）
// ---------------------------------------------------------------------------

function readLebU32(buf, position, end, label) {
  let value = 0
  let shift = 0
  for (let index = 0; index < 5; index += 1) {
    if (position >= end) fail(`WASM ${label} 的 LEB128 被截断`)
    const byte = buf[position]
    position += 1
    if (index === 4 && (byte & 0xf0) !== 0) fail(`WASM ${label} 的 LEB128 溢出或过长`)
    value += (byte & 0x7f) * 2 ** shift
    if ((byte & 0x80) === 0) return { value: value >>> 0, next: position }
    shift += 7
  }
  fail(`WASM ${label} 的 LEB128 过长`)
}

function readLebU64(buf, position, end, label) {
  let value = 0n
  let shift = 0n
  for (let index = 0; index < 10; index += 1) {
    if (position >= end) fail(`WASM ${label} 的 LEB128 被截断`)
    const byte = buf[position]
    position += 1
    if (index === 9 && (byte & 0xfe) !== 0) fail(`WASM ${label} 的 LEB128 溢出或过长`)
    value |= BigInt(byte & 0x7f) << shift
    if ((byte & 0x80) === 0) return { value, next: position }
    shift += 7n
  }
  fail(`WASM ${label} 的 LEB128 过长`)
}

function readWasmName(buf, position, end, label) {
  const length = readLebU32(buf, position, end, `${label} 长度`)
  const start = length.next
  const stop = start + length.value
  if (stop > end) fail(`WASM ${label} 越界`)
  return {
    value: decodeUtf8(buf.subarray(start, stop), `WASM ${label}`),
    next: stop,
  }
}

function skipWasmLimits(buf, position, end, isMemory, label) {
  const flagsResult = readLebU32(buf, position, end, `${label} limits flags`)
  let next = flagsResult.next
  const flags = flagsResult.value
  if ((flags & ~0x7) !== 0) fail(`WASM ${label} 的 limits flags 无效：${flags}`)
  if (!isMemory && (flags & 0x2) !== 0) fail(`WASM ${label} 的 table limits 不能声明 shared`)
  if ((flags & 0x2) !== 0 && (flags & 0x1) === 0) {
    fail(`WASM ${label} 的 shared limits 必须同时声明最大值`)
  }
  const is64 = (flags & 0x4) !== 0
  const readBound = what => {
    const result = is64
      ? readLebU64(buf, next, end, `${label} ${what}`)
      : readLebU32(buf, next, end, `${label} ${what}`)
    next = result.next
  }
  readBound('min')
  if ((flags & 0x1) !== 0) readBound('max')
  return next
}

function parseWasmModule(bytes) {
  if (bytes.length < 8) fail('WASM 文件过小，缺少 magic 或 version')
  if (!bytes.subarray(0, 4).equals(WASM_MAGIC)) fail('WASM magic 无效（应为 \\0asm）')
  if (bytes.readUInt32LE(4) !== 1) fail('WASM binary version 必须为 1')

  const imports = []
  const exports = []
  let sawImports = false
  let sawExports = false
  let offset = 8

  while (offset < bytes.length) {
    const sectionId = bytes[offset]
    offset += 1
    if (sectionId > 12) fail(`WASM section id 无效：${sectionId}`)
    const sectionSize = readLebU32(bytes, offset, bytes.length, 'section size')
    offset = sectionSize.next
    const end = offset + sectionSize.value
    if (end > bytes.length) fail('WASM section 越界')

    if (sectionId === 2) {
      if (sawImports) fail('WASM 包含重复的 import section')
      sawImports = true
      let position = offset
      const count = readLebU32(bytes, position, end, 'import count')
      position = count.next
      if (count.value > 1_000_000) fail('WASM import 数量异常')
      for (let index = 0; index < count.value; index += 1) {
        const module = readWasmName(bytes, position, end, 'import module')
        position = module.next
        const field = readWasmName(bytes, position, end, 'import field')
        position = field.next
        if (position >= end) fail('WASM import 描述被截断')
        const kind = bytes[position]
        position += 1
        switch (kind) {
          case 0: {
            const typeIndex = readLebU32(bytes, position, end, 'import typeidx')
            position = typeIndex.next
            break
          }
          case 1: {
            if (position >= end) fail('WASM table import 描述被截断')
            const refType = bytes[position]
            position += 1
            if (refType !== 0x70 && refType !== 0x6f) {
              fail(`WASM table import 的 reftype 无效：0x${refType.toString(16)}`)
            }
            position = skipWasmLimits(bytes, position, end, false, 'table import')
            break
          }
          case 2: {
            position = skipWasmLimits(bytes, position, end, true, 'memory import')
            break
          }
          case 3: {
            if (position + 2 > end) fail('WASM global import 描述被截断')
            const valueType = bytes[position]
            const mutable = bytes[position + 1]
            position += 2
            if (![0x7f, 0x7e, 0x7d, 0x7c, 0x7b, 0x70, 0x6f].includes(valueType)) {
              fail(`WASM global import 的 value type 无效：0x${valueType.toString(16)}`)
            }
            if (mutable !== 0 && mutable !== 1) fail('WASM global import 的 mutability 无效')
            break
          }
          case 4: {
            if (position >= end) fail('WASM tag import 描述被截断')
            const attribute = bytes[position]
            position += 1
            if (attribute !== 0) fail('WASM tag import 的 attribute 无效')
            const typeIndex = readLebU32(bytes, position, end, 'tag typeidx')
            position = typeIndex.next
            break
          }
          default:
            fail(`WASM import kind 无效：${kind}`)
        }
        imports.push({ module: module.value, field: field.value, kind })
      }
      if (position !== end) fail('WASM import section 末尾存在多余数据')
    } else if (sectionId === 7) {
      if (sawExports) fail('WASM 包含重复的 export section')
      sawExports = true
      let position = offset
      const count = readLebU32(bytes, position, end, 'export count')
      position = count.next
      if (count.value > 1_000_000) fail('WASM export 数量异常')
      const seen = new Set()
      for (let index = 0; index < count.value; index += 1) {
        const name = readWasmName(bytes, position, end, 'export name')
        position = name.next
        if (position >= end) fail('WASM export 描述被截断')
        const kind = bytes[position]
        position += 1
        if (kind > 4) fail(`WASM export kind 无效：${kind}`)
        const exportIndex = readLebU32(bytes, position, end, 'export index')
        position = exportIndex.next
        if (seen.has(name.value)) fail(`WASM 导出名重复：${name.value}`)
        seen.add(name.value)
        exports.push({ name: name.value, kind, index: exportIndex.value })
      }
      if (position !== end) fail('WASM export section 末尾存在多余数据')
    }
    offset = end
  }
  if (offset !== bytes.length) fail('WASM 文件末尾存在多余数据')

  for (const item of imports) {
    const module = item.module.toLowerCase()
    if (module === 'wasi_snapshot_preview1' || module.startsWith('wasi:')) {
      fail(`WASM 禁止导入 WASI 接口：${item.module}.${item.field}`)
    }
  }
  for (const item of imports) {
    if (
      item.module !== 'agent2api' ||
      (item.field !== 'call' && item.field !== 'read')
    ) {
      fail(
        `WASM 导入了未授权的宿主接口：${item.module}.${item.field}（仅允许 agent2api.call 与 agent2api.read）`,
      )
    }
    if (item.kind !== 0) {
      fail(`WASM 宿主接口 ${item.module}.${item.field} 必须是函数导入`)
    }
  }
  for (const required of REQUIRED_EXPORTS) {
    const exported = exports.find(item => item.name === required)
    if (!exported) fail(`WASM 缺少必需导出：${required}`)
    if (exported.kind !== 0) {
      fail(`WASM 导出 ${required} 必须是函数（kind=0，实际 kind=${exported.kind}）`)
    }
  }
  const memory = exports.find(item => item.name === 'memory')
  if (!memory) fail('WASM 缺少必需导出：memory')
  if (memory.kind !== 2) {
    fail(`WASM 导出 memory 必须是线性内存（kind=2，实际 kind=${memory.kind}）`)
  }
  return { imports, exports }
}

// ---------------------------------------------------------------------------
// 包级校验
// ---------------------------------------------------------------------------

function validateFileSet(files, directories, packInfo) {
  const iconPrefix = `${packInfo.icons}/`
  const explicit = new Set(['pack.json', 'wasm.json', packInfo.entry])
  let iconCount = 0
  let licenseCount = 0
  for (const [name, data] of files) {
    if (explicit.has(name)) continue
    if (isUiPath(name)) fail(`ZIP 不允许包含 UI 文件：${name}`)
    if (name.startsWith(iconPrefix)) {
      const relative = name.slice(iconPrefix.length)
      if (!relative || !isImagePath(relative)) {
        fail(`ZIP 的 icons 目录包含非图片文件：${name}`)
      }
      iconCount += 1
      continue
    }
    if (name.startsWith('licenses/')) {
      if (!isTextData(data)) fail(`ZIP 的 licenses 文件不是 UTF-8 文本：${name}`)
      licenseCount += 1
      continue
    }
    fail(`ZIP 包含额外文件：${name}`)
  }
  const names = [...files.keys()]
  for (const directory of directories) {
    const prefix = `${directory}/`
    if (!names.some(name => name.startsWith(prefix))) {
      fail(`ZIP 包含额外目录：${directory}/`)
    }
  }
  return { iconCount, licenseCount }
}

function parseSha256Sidecar(text, zipName) {
  const lines = text
    .replace(/^\uFEFF/, '')
    .split(/\r?\n/)
    .map(line => line.trim())
    .filter(Boolean)
  if (lines.length !== 1) fail('.sha256 必须且只能包含一行 SHA-256 摘要')
  const match = /^([0-9a-fA-F]{64})(?:[ \t]+\*?(.+))?$/.exec(lines[0])
  if (!match) fail(`.sha256 格式无效：${lines[0]}`)
  if (match[2] !== undefined) {
    const listedName = match[2].trim()
    if (basename(listedName) !== zipName) {
      fail(`.sha256 记录的文件名（${listedName}）与 ZIP 文件名（${zipName}）不一致`)
    }
  }
  return match[1].toLowerCase()
}

function main() {
  const args = process.argv.slice(2)
  if (args.length === 1 && (args[0] === '--help' || args[0] === '-h')) {
    usage()
    return
  }
  if (args.length !== 1) {
    usage()
    fail('必须且只能提供一个 ZIP 文件路径')
  }
  if (args[0].startsWith('-')) fail(`未知参数：${args[0]}`)
  const zipPath = resolve(process.cwd(), args[0])
  let stat
  try {
    stat = lstatSync(zipPath)
  } catch {
    fail(`ZIP 文件不存在：${zipPath}`)
  }
  if (stat.isSymbolicLink() || !stat.isFile()) fail(`不是普通 ZIP 文件：${zipPath}`)
  if (stat.size === 0) fail('ZIP 文件为空')
  if (stat.size > ZIP_LIMIT) fail(`ZIP 超过 24 MiB：${stat.size} 字节`)
  let zipBytes
  try {
    zipBytes = readFileSync(zipPath)
  } catch (error) {
    fail(`无法读取 ZIP：${error.message}`)
  }
  const zipName = basename(zipPath)
  console.log(`校验：${zipPath}`)

  const zip = parseZip(zipBytes)
  console.log(
    `[OK] ZIP 结构：${zip.entries.length} 个文件，store/deflate 解析与 CRC32 校验通过`,
  )

  const packBytes = zip.files.get('pack.json')
  if (!packBytes) fail('ZIP 根目录缺少 pack.json')
  const packInfo = validatePackManifest(
    parseJsonBytes(packBytes, 'ZIP 内 pack.json'),
    'ZIP 内 pack.json',
  )
  console.log(
    `[OK] pack.json：id=${packInfo.id} version=${packInfo.version} provider=${packInfo.provider} ` +
      `entry=${packInfo.entry} icons=${packInfo.icons}`,
  )

  const expectedName = `${packInfo.id}-${packInfo.version}-${TARGET}.zip`
  if (zipName !== expectedName) {
    fail(`ZIP 文件名不符合规范：期望 ${expectedName}，实际 ${zipName}`)
  }
  console.log(`[OK] 文件名：${zipName}`)

  const wasmJsonBytes = zip.files.get('wasm.json')
  if (!wasmJsonBytes) fail('ZIP 根目录缺少 wasm.json')
  if (wasmJsonBytes.length > WASM_JSON_LIMIT) {
    fail(`wasm.json 超过 32 KiB：${wasmJsonBytes.length} 字节`)
  }
  const wasmInfo = validateWasmManifest(
    parseJsonBytes(wasmJsonBytes, 'ZIP 内 wasm.json'),
    'ZIP 内 wasm.json',
  )
  console.log(
    `[OK] wasm.json：abi=1 origins=${wasmInfo.origins.length} memory_mib=${wasmInfo.memory} ` +
      `（${wasmJsonBytes.length} 字节）`,
  )

  const wasmBytes = zip.files.get(packInfo.entry)
  if (!wasmBytes) fail(`ZIP 缺少 pack.json 声明的入口：${packInfo.entry}`)
  if (wasmBytes.length === 0) fail(`WASM 入口为空：${packInfo.entry}`)
  if (wasmBytes.length > WASM_LIMIT) {
    fail(`WASM 入口超过 16 MiB：${wasmBytes.length} 字节`)
  }
  if (!wasmBytes.subarray(0, 4).equals(WASM_MAGIC)) {
    fail(`WASM 入口 magic 无效（应以 \\0asm 开头）：${packInfo.entry}`)
  }
  console.log(`[OK] WASM 入口：${packInfo.entry}（${wasmBytes.length} 字节，magic 正确）`)

  const wasm = parseWasmModule(wasmBytes)
  const importList = wasm.imports.length
    ? wasm.imports.map(item => `${item.module}.${item.field}`).join(', ')
    : '无'
  console.log(`[OK] WASM imports：${importList}`)
  console.log(`[OK] WASM exports：memory（线性内存）, ${REQUIRED_EXPORTS.join(', ')}（均为函数）`)

  const counts = validateFileSet(zip.files, zip.directories, packInfo)
  console.log(
    `[OK] 文件集合：仅包含清单、入口、${counts.iconCount} 个图片与 ${counts.licenseCount} 个许可文本，无额外文件/UI`,
  )

  const actualHash = createHash('sha256').update(zipBytes).digest('hex')
  const sidecarPath = `${zipPath}.sha256`
  if (existsSync(sidecarPath)) {
    const sidecarStat = lstatSync(sidecarPath)
    if (sidecarStat.isSymbolicLink() || !sidecarStat.isFile()) {
      fail(`.sha256 不是普通文件：${sidecarPath}`)
    }
    const expectedHash = parseSha256Sidecar(readFileSync(sidecarPath, 'utf8'), zipName)
    if (actualHash !== expectedHash) {
      fail(`SHA-256 与 .sha256 不一致：期望 ${expectedHash}，实际 ${actualHash}`)
    }
    console.log(`[OK] SHA-256：${actualHash}（与 ${basename(sidecarPath)} 一致）`)
  } else {
    console.log(`[SKIP] 同目录未找到 ${basename(sidecarPath)}，跳过 SHA-256 核对`)
  }

  console.log(`校验通过：${expectedName}`)
}

try {
  main()
} catch (error) {
  console.error(`[FAIL] ${error?.message ?? error}`)
  process.exitCode = 1
}
