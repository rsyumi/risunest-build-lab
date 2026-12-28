import assert from 'node:assert/strict'
import { readFileSync, realpathSync, writeFileSync } from 'node:fs'
import { basename, join } from 'node:path'
import { DatabaseSync } from 'node:sqlite'

// Called only after the runner verifies a fresh owned agent profile against the attached app.
export function readOwnedStreamCheckpoint(nativeData, ticket) {
    assert.match(ticket.epoch, /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/)
    assert.match(ticket.sequence, /^[1-9][0-9]*$/)
    const file = join(realpathSync(nativeData), 'persistent', 'device.sqlite')
    assert.equal(realpathSync(file), file, 'Device database resolves inside the verified synthetic profile')
    const database = new DatabaseSync(file, { readOnly: true })
    try {
        const row = database.prepare(`
            SELECT CAST(json_extract(value, '$.sequence') AS TEXT) AS sequence, json_extract(value, '$.text') AS text
            FROM device_settings WHERE key = ?
        `).get(`native-generation-stream-partial-v1:${ticket.epoch}:${ticket.sequence}`)
        return row ? { sequence: row.sequence, text: row.text } : null
    } finally {
        database.close()
    }
}

export const nativeTestEntry = 'ollama_ui_verification::run_app'
export const nativeProfileEnvironment = 'RISUNEST_OLLAMA_UI_PROFILE'
export const coldModuleScenario = 'MODULE-JSON-COLD'
export const coldModuleFilename = 'synthetic-cold-module.json'

export function stageColdModuleLaunch(caseOutput) {
    const directory = realpathSync(caseOutput)
    assert.equal(basename(directory), coldModuleScenario, 'Only the owned cold module scenario can stage an argv file')
    const path = join(directory, coldModuleFilename)
    const fixture = readFileSync(new URL(`../../fixtures/ui/${coldModuleFilename}`, import.meta.url))
    writeFileSync(path, fixture, { flag: 'wx' })
    let first = true
    return () => {
        if (!first) return []
        first = false
        return [path]
    }
}

export function launchSpecification(mode, profile, environment = {}) {
    assert.ok(['binary', 'test-executable'].includes(mode), 'Known native UI launch mode')
    assert.ok(profile.length <= 32 && /^agent-ollama-[0-9a-f]{12}-[0-9]+$/.test(profile), 'Owned synthetic profile')
    const env = { ...environment }
    delete env[nativeProfileEnvironment]
    if (mode === 'test-executable') {
        env[nativeProfileEnvironment] = profile
        return { args: ['--ignored', '--exact', nativeTestEntry, '--test-threads=1'], env }
    }
    return { args: [`--profile=${profile}`], env }
}

export function ownedCommandLinePattern(executable, mode, profile) {
    const escape = value => value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
    const file = escape(executable)
    const args = launchSpecification(mode, profile).args.map(escape).join(' ')
    return `^(?:"${file}"|${file}) ${args}$`
}

export const ownedProcessScript = [
    '$ErrorActionPreference = "Stop"',
    '$owned = Get-CimInstance Win32_Process -Filter ("ProcessId = " + $env:RISUNEST_UI_PID)',
    'if (-not $owned) { throw "owned process no longer exists" }',
    'if (-not [StringComparer]::OrdinalIgnoreCase.Equals($owned.ExecutablePath, $env:RISUNEST_UI_EXE)) { throw "process executable mismatch" }',
    'if ($env:RISUNEST_UI_MODE -eq "test-executable") {',
    '    if ($owned.CommandLine -cnotmatch $env:RISUNEST_UI_COMMAND_PATTERN) { throw "process launch arguments mismatch" }',
    '} elseif ($env:RISUNEST_UI_MODE -eq "binary") {',
    '    $profilePattern = "(?:^|\\s)" + [regex]::Escape("--profile=" + $env:RISUNEST_UI_PROFILE) + "(?:\\s|$)"',
    '    if ($owned.CommandLine -notmatch $profilePattern) { throw "process profile mismatch" }',
    '} else { throw "unknown owned process mode" }',
    '$process = Get-Process -Id ([int]$env:RISUNEST_UI_PID)',
    '$created = $process.StartTime.ToUniversalTime().ToString("o")',
    'if ($env:RISUNEST_UI_CREATED -and $created -cne $env:RISUNEST_UI_CREATED) { throw "process creation identity mismatch" }',
    'if ($env:RISUNEST_UI_ACTION -eq "close") { if (-not $process.CloseMainWindow()) { throw "owned window did not accept graceful close" } }',
    'elseif ($env:RISUNEST_UI_ACTION -eq "crash") { $process.Kill() }',
    'elseif ($env:RISUNEST_UI_ACTION -ne "identity") { throw "unknown owned process action" }',
    '@{created=$created} | ConvertTo-Json -Compress',
].join('\n')
