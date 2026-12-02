// Observe real product IPC without importing or replacing generation logic.
export function installCommandWitness(internals) {
    if (!internals || typeof internals.invoke !== 'function') throw new Error('ollama-ui:native-invoke-missing')
    const original = internals.invoke.bind(internals)
    const events = []
    const generationEnds = []
    const pluginCalls = { count: 0, delivered: [] }
    const conversationReads = { complete: 0, windowed: 0, maxWindowRows: 0, earliestWindowStart: null }
    let barrier = null
    let release = null
    let blocked = null
    let active = false
    let order = 0
    let blockTokenizer = false
    const clone = value => value === undefined ? null : JSON.parse(JSON.stringify(value))
    const observed = new Set([
        'native_generation_host_init', 'native_generation_reserve_ollama', 'native_generation_execute',
        'native_generation_cancel', 'native_generation_status', 'native_generation_proof',
        'native_generation_capture_witness', 'native_generation_active', 'native_generation_stream',
    ])
    const invoke = async (command, args, options) => {
        if (blockTokenizer && command === 'tokenize_batch') throw new Error('Command tokenize_batch not found')
        if (!active) return original(command, args, options)
        if (command === 'native_generation_host_exchange') {
            const result = await original(command, args, options)
            if (result?.state === 'call') {
                pluginCalls.count++
                if (pluginCalls.delivered.length < 8) {
                    const { kind, mode } = result.call
                    pluginCalls.delivered.push({ id: result.id, kind, mode })
                }
            }
            return result
        }
        if (command === 'pds_read_conversation') conversationReads.complete += 1
        if (command === 'pds_read_conversation_window') {
            conversationReads.windowed += 1
            const result = await original(command, args, options)
            const rows = result?.value.messages.length ?? 0
            const start = result?.value.startIndex
            conversationReads.maxWindowRows = Math.max(conversationReads.maxWindowRows, rows)
            if (rows && Number.isSafeInteger(start)) {
                conversationReads.earliestWindowStart = Math.min(conversationReads.earliestWindowStart ?? start, start)
            }
            return result
        }
        if (!observed.has(command)) return original(command, args, options)
        const event = { command, state: 'pending', result: null, invocationOrder: ++order, completionOrder: null }
        if (command === 'native_generation_reserve_ollama') {
            const kind = args?.request?.intent?.kind
            event.intentKind = kind === 'ordinary' || kind === 'continue' ? kind : null
            const multiplier = args?.request?.historyWindow?.multiplier
            event.historyWindowMultiplier = Number.isFinite(multiplier) ? multiplier : null
        }
        if (command === 'native_generation_stream') {
            event.streamRequest = { ticket: clone(args?.ticket), have: args?.have ?? null }
        }
        events.push(event)
        try {
            const result = await original(command, args, options)
            event.completionOrder = ++order
            event.state = 'resolved'
            // Host input, request settings and witness hashes are deliberately omitted.
            if (command !== 'native_generation_host_init' && command !== 'native_generation_capture_witness') {
                event.result = clone(result)
            }
            const matches = barrier === 'before-execute' && command === 'native_generation_capture_witness'
                || barrier === 'terminal-proof' && command === 'native_generation_proof'
                    && result?.at !== 'issued' && result?.receipts?.output
            if (matches) {
                blocked = barrier
                barrier = null
                await new Promise(resolve => { release = resolve })
                blocked = null
                release = null
            }
            return result
        } catch (error) {
            event.completionOrder ??= ++order
            event.state = 'rejected'
            throw error
        }
    }
    const inspectionCommands = new Set([
        'native_startup_status', 'pds_open', 'pds_replace_begin', 'pds_replace_put_root', 'pds_replace_put_presets',
        'pds_replace_add_characters', 'pds_replace_commit', 'pds_set_device_setting',
        'pds_write_plugin_permission', 'pds_write_plugin_permission_grant',
        'pds_read_conversation', 'pds_read_revision', 'pds_read_root', 'pds_hypa_embedding_usage',
        'native_generation_status', 'native_generation_proof', 'native_generation_active',
        'ollama_ui_arm', 'ollama_ui_snapshot', 'ollama_ui_release', 'ollama_ui_retire',
    ])
    return Object.freeze({
        invoke,
        blockTokenizeBatch() { blockTokenizer = true },
        inspect(command, args) {
            if (!inspectionCommands.has(command)) throw new Error('ollama-ui:inspection-command-refused')
            return original(command, args)
        },
        begin() {
            if (active || blocked) throw new Error('ollama-ui:witness-active')
            events.length = 0
            generationEnds.length = 0
            pluginCalls.count = 0
            pluginCalls.delivered.length = 0
            conversationReads.complete = 0
            conversationReads.windowed = 0
            conversationReads.maxWindowRows = 0
            conversationReads.earliestWindowStart = null
            active = true
        },
        arm(value) {
            if (!['before-execute', 'terminal-proof'].includes(value) || barrier || blocked) {
                throw new Error('ollama-ui:invalid-barrier')
            }
            barrier = value
        },
        resume() {
            if (!release) throw new Error('ollama-ui:barrier-not-held')
            release()
        },
        recordGenerationEnd(record) {
            if (active) generationEnds.push(clone(record))
        },
        snapshot() { return clone({ events, generationEnds, blocked, active, conversationReads, pluginCalls }) },
        end() {
            if (blocked || barrier) throw new Error('ollama-ui:unresolved-barrier')
            active = false
            return clone({ events, generationEnds, blocked, active, conversationReads, pluginCalls })
        },
    })
}


export function hasStatusAfterIssuedProof(value) {
    return value.events.some(event =>
        event.command === 'native_generation_proof' && event.state === 'resolved' && event.result?.at === 'issued'
        && Number.isSafeInteger(event.completionOrder)
        && value.events.some(next => next.command === 'native_generation_status'
            && (next.state === 'pending' || next.state === 'resolved')
            && Number.isSafeInteger(next.invocationOrder) && next.invocationOrder > event.completionOrder))
}
