#!/usr/bin/env node
/**
 * Configure DeepSeek Harness Uncensored (DSHU), official DeepSeek Harness (DSH),
 * and/or Google Antigravity (`agy`) to connect to Asumi Desktop via standard MCP
 * (Streamable HTTP) + Filesystem Skills + persistent Asumi persona / theme / official Gemini API route.
 *
 * Usage:
 *   node scripts/setup-dsh.mjs [--target auto|dshu|dsh|agy|both|all] [--profile desktop] [--port 3099] [--dry-run]
 *
 * Defaults to `--target auto` (syncs every detected home among `~/.dsh-uncensored`, `~/.dsh`, and `~/.gemini/config`).
 */

import {
  copyFileSync,
  existsSync,
  lstatSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync
} from 'node:fs'
import { homedir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import YAML from 'yaml'

const here = dirname(fileURLToPath(import.meta.url))
const repoRoot = resolve(here, '..')

const args = process.argv.slice(2)
const readFlag = (flag, fallback) => {
  const idx = args.indexOf(flag)
  return idx >= 0 && args[idx + 1] ? args[idx + 1] : fallback
}

const target = readFlag('--target', 'auto').toLowerCase()
const profile = readFlag('--profile', 'desktop')
const port = Number.parseInt(readFlag('--port', process.env.ASUMI_MCP_PORT || '3099'), 10) || 3099
const dryRun = args.includes('--dry-run')
const mcpUrl = `http://127.0.0.1:${port}/mcp`

const dshuDir = join(homedir(), '.dsh-uncensored')
const dshDir = join(homedir(), '.dsh')
const agyConfigDir = join(homedir(), '.gemini', 'config')
const agyInstalled = existsSync(agyConfigDir) || existsSync('/Applications/Antigravity.app')

const homes = []
let setupAgy = false

if (process.env.DSH_HOME && target !== 'agy') {
  const dir = process.env.DSH_HOME
  homes.push({ label: 'DSH_HOME', dir, isDshu: dir.includes('.dsh-uncensored') })
} else if (target === 'auto' || target === 'all') {
  if (existsSync(dshuDir)) homes.push({ label: 'DSHU', dir: dshuDir, isDshu: true })
  if (existsSync(dshDir)) homes.push({ label: 'DSH', dir: dshDir, isDshu: false })
  if (target === 'all' || agyInstalled) setupAgy = true
  if (homes.length === 0 && !setupAgy) {
    homes.push({ label: 'DSHU', dir: dshuDir, isDshu: true })
  }
} else {
  if (target === 'dshu' || target === 'both') {
    homes.push({ label: 'DSHU', dir: dshuDir, isDshu: true })
  }
  if (target === 'dsh' || target === 'both') {
    homes.push({ label: 'DSH', dir: dshDir, isDshu: false })
  }
  if (target === 'agy') {
    setupAgy = true
  }
}

const skillsRoot = join(repoRoot, 'integrations/dsh/skills')
const skillDirs = readdirSync(skillsRoot, { withFileTypes: true })
  .filter((d) => d.isDirectory() && existsSync(join(skillsRoot, d.name, 'SKILL.md')))
  .map((d) => d.name)

const mcpRow = {
  id: 'mcp-asumi',
  name: '@deepseek-ai/dsh-mcp-client',
  config: {
    transport: 'streamable-http',
    serverName: 'asumi',
    url: mcpUrl,
    failOnStartupError: false,
    reconnect: {
      enabled: true
    }
  }
}

/**
 * Insert or update a top-level plugin config row in `cordis.patch.yml`
 * (kept before any `- insert:` entries so Cordis patches existing bundle rows cleanly).
 */
function upsertTopLevelRow(entries, row) {
  const existingIdx = entries.findIndex((entry) => entry && !Array.isArray(entry.insert) && entry.id === row.id)
  if (existingIdx >= 0) {
    entries[existingIdx] = row
    return
  }
  const insertIdx = entries.findIndex((entry) => entry && Array.isArray(entry.insert))
  if (insertIdx >= 0) {
    entries.splice(insertIdx, 0, row)
  } else {
    entries.push(row)
  }
}

for (const { label, dir: dshHome, isDshu } of homes) {
  console.log(`\n[setup-dsh] Target: ${label} (${dshHome})`)

  // 1. Install all bundled filesystem Skills
  for (const skillName of skillDirs) {
    const skillSrc = join(skillsRoot, skillName, 'SKILL.md')
    const skillDst = join(dshHome, 'skills', skillName, 'SKILL.md')
    console.log(`[setup-dsh] Skill:  ${skillDst}`)
    if (!dryRun) {
      mkdirSync(dirname(skillDst), { recursive: true })
      copyFileSync(skillSrc, skillDst)
    }
  }

  // 2. Register Streamable HTTP MCP client + prompt/theme config in profile cordis.patch.yml
  const patchPath = join(dshHome, 'profiles', profile, 'cordis.patch.yml')
  if (!existsSync(patchPath)) {
    console.warn(`[setup-dsh] Profile patch file not found: ${patchPath}`)
    console.warn('[setup-dsh] Start the workbench once, or pass --profile <name>.')
    continue
  }

  const raw = readFileSync(patchPath, 'utf8')
  let entries = YAML.parse(raw)
  if (!Array.isArray(entries)) entries = []

  let updated = false
  for (const entry of entries) {
    if (entry && Array.isArray(entry.insert)) {
      const idx = entry.insert.findIndex((row) => row && row.id === 'mcp-asumi')
      if (idx >= 0) {
        entry.insert[idx] = mcpRow
        updated = true
        break
      }
    }
  }

  if (!updated) {
    entries.push({ insert: [mcpRow] })
  }

  if (isDshu) {
    upsertTopLevelRow(entries, {
      id: 'uncensored-armor',
      name: '@deepseek-ai/dsh-uncensored-armor',
      config: {
        language: 'none',
        boost: false
      }
    })
  }

  if (!args.includes('--no-theme')) {
    upsertTopLevelRow(entries, {
      id: 'dsh-asumi-theme',
      name: 'dsh-asumi-theme',
      config: {
        persona: true,
        uncensoredCore: isDshu
      }
    })
  }

  // Enable official Google Gemini API provider via built-in `@deepseek-ai/dsh-llm-pi-ai`
  // while preserving any other providers the user already configured in `llm-pi-ai`.
  if (!args.includes('--no-gemini')) {
    const existingPiAi = entries.find(
      (entry) => entry && !Array.isArray(entry.insert) && entry.id === 'llm-pi-ai'
    )
    const existingConfig =
      existingPiAi && existingPiAi.config && typeof existingPiAi.config === 'object'
        ? existingPiAi.config
        : {}
    const existingProviders =
      existingConfig.providers && typeof existingConfig.providers === 'object'
        ? existingConfig.providers
        : {}
    upsertTopLevelRow(entries, {
      id: 'llm-pi-ai',
      name: '@deepseek-ai/dsh-llm-pi-ai',
      config: {
        ...existingConfig,
        providers: {
          ...existingProviders,
          google: {
            displayName: 'Google Gemini',
            apiKeyEnv: 'GEMINI_API_KEY',
            ...(existingProviders.google && typeof existingProviders.google === 'object'
              ? existingProviders.google
              : {})
          }
        }
      }
    })
  }

  const nextYaml = YAML.stringify(entries, { lineWidth: 120 })
  console.log(`[setup-dsh] MCP:    ${mcpUrl}`)
  console.log(`[setup-dsh] Patch:  ${patchPath}`)

  if (dryRun) {
    console.log('\n--- dry-run preview ---\n' + nextYaml)
  } else {
    const backupPath = `${patchPath}.bak`
    if (!existsSync(backupPath)) {
      copyFileSync(patchPath, backupPath)
      console.log(`[setup-dsh] Backup: ${backupPath}`)
    }
    writeFileSync(patchPath, nextYaml, 'utf8')
  }

  // 3. Link & register `dsh-asumi-theme` bundle in the desktop profile
  const themeSrc = join(repoRoot, 'integrations/dsh-asumi-theme')
  const profileDir = join(dshHome, 'profiles', profile)
  const pkgPath = join(profileDir, 'package.json')
  const linkPath = join(profileDir, 'node_modules', 'dsh-asumi-theme')

  if (existsSync(themeSrc) && existsSync(pkgPath) && !args.includes('--no-theme')) {
    console.log(`[setup-dsh] Theme:  ${linkPath} -> ${themeSrc}`)
    if (!dryRun) {
      mkdirSync(dirname(linkPath), { recursive: true })
      try {
        if (lstatSync(linkPath)) rmSync(linkPath, { recursive: true, force: true })
      } catch {
        /* link does not exist yet */
      }
      symlinkSync(themeSrc, linkPath, 'dir')

      const pkgBackup = `${pkgPath}.bak`
      if (!existsSync(pkgBackup)) copyFileSync(pkgPath, pkgBackup)

      const pkg = JSON.parse(readFileSync(pkgPath, 'utf8'))
      pkg.dependencies = pkg.dependencies || {}
      pkg.dependencies['dsh-asumi-theme'] = `link:${themeSrc}`
      pkg.dsh = pkg.dsh || {}
      pkg.dsh.profile = pkg.dsh.profile || {}
      pkg.dsh.profile.bundles = Array.isArray(pkg.dsh.profile.bundles)
        ? pkg.dsh.profile.bundles
        : ['@deepseek-ai/dsh-base', '@deepseek-ai/dsh-web-app']
      if (!pkg.dsh.profile.bundles.includes('dsh-asumi-theme')) {
        pkg.dsh.profile.bundles.push('dsh-asumi-theme')
      }
      writeFileSync(pkgPath, JSON.stringify(pkg, null, 2) + '\n', 'utf8')
    }
  }
}

if (setupAgy) {
  console.log(`\n[setup-dsh] Target: Antigravity (${agyConfigDir})`)

  // 1. Install global skills into `~/.gemini/config/skills/<name>/SKILL.md`
  for (const skillName of skillDirs) {
    const skillSrc = join(skillsRoot, skillName, 'SKILL.md')
    const skillDst = join(agyConfigDir, 'skills', skillName, 'SKILL.md')
    console.log(`[setup-dsh] Skill:  ${skillDst}`)
    if (!dryRun) {
      mkdirSync(dirname(skillDst), { recursive: true })
      copyFileSync(skillSrc, skillDst)
    }
  }

  // 2. Register Streamable HTTP MCP server in `~/.gemini/config/mcp_config.json`
  const mcpConfigPath = join(agyConfigDir, 'mcp_config.json')
  let mcpConfig = {}
  let hadNonEmptyFile = false
  if (existsSync(mcpConfigPath)) {
    const raw = readFileSync(mcpConfigPath, 'utf8').trim()
    if (raw.length > 0) {
      hadNonEmptyFile = true
      mcpConfig = JSON.parse(raw)
    }
  }
  if (!mcpConfig || typeof mcpConfig !== 'object' || Array.isArray(mcpConfig)) {
    mcpConfig = {}
  }
  if (!mcpConfig.mcpServers || typeof mcpConfig.mcpServers !== 'object') {
    mcpConfig.mcpServers = {}
  }
  mcpConfig.mcpServers.asumi = { url: mcpUrl }

  const nextJson = JSON.stringify(mcpConfig, null, 2) + '\n'
  console.log(`[setup-dsh] MCP:    ${mcpUrl}`)
  console.log(`[setup-dsh] Config: ${mcpConfigPath}`)

  if (dryRun) {
    console.log('\n--- dry-run preview (Antigravity mcp_config.json) ---\n' + nextJson)
  } else {
    mkdirSync(agyConfigDir, { recursive: true })
    if (hadNonEmptyFile) {
      const backupPath = `${mcpConfigPath}.bak`
      if (!existsSync(backupPath)) {
        copyFileSync(mcpConfigPath, backupPath)
        console.log(`[setup-dsh] Backup: ${backupPath}`)
      }
    }
    writeFileSync(mcpConfigPath, nextJson, 'utf8')
  }
}

if (!dryRun) {
  console.log('\n[setup-dsh] Done! Restart DeepSeek Harness / DSHU / Antigravity to connect.')
}
