#!/usr/bin/env node
/**
 * Configure DeepSeek Harness Uncensored (DSHU) or official DeepSeek Harness (DSH)
 * to connect to Asumi Desktop via standard MCP (Streamable HTTP) + Filesystem Skills.
 *
 * Usage:
 *   node scripts/setup-dsh.mjs [--target dshu|dsh|both] [--profile desktop] [--port 3099] [--dry-run]
 *
 * Defaults to `--target dshu` (`~/.dsh-uncensored`).
 */

import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from 'node:fs'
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

const target = readFlag('--target', 'dshu').toLowerCase()
const profile = readFlag('--profile', 'desktop')
const port = Number.parseInt(readFlag('--port', process.env.ASUMI_MCP_PORT || '3099'), 10) || 3099
const dryRun = args.includes('--dry-run')
const mcpUrl = `http://127.0.0.1:${port}/mcp`

const homes = []
if (process.env.DSH_HOME) {
  homes.push({ label: 'DSH_HOME', dir: process.env.DSH_HOME })
} else {
  if (target === 'dshu' || target === 'both') {
    homes.push({ label: 'DSHU', dir: join(homedir(), '.dsh-uncensored') })
  }
  if (target === 'dsh' || target === 'both') {
    homes.push({ label: 'DSH', dir: join(homedir(), '.dsh') })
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

for (const { label, dir: dshHome } of homes) {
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

  // 2. Register Streamable HTTP MCP client in profile cordis.patch.yml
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
}

if (!dryRun) {
  console.log('\n[setup-dsh] Done! Restart DeepSeek Harness Uncensored to connect.')
}
