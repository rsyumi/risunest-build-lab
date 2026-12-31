// Observe real product IPC without importing or replacing generation logic.
export function installCommandWitness(internals) {
    if (!internals || typeof internals.invoke !== 'function') throw new Error('ollama-ui:native-invoke-missing')
    const original = internals.invoke.bind(internals)
    const events = []
    const generationEnds = []
    const notifications = []
    const openedModules = []
    const moduleJobIds = new Set()
    const allChatsExports = []
    const allChatsImports = []
    const chatDuplicates = []
    const duplicateDestinationReads = { complete: 0, windowed: 0, maxWindowRows: 0 }
    const pluginCalls = { count: 0, delivered: [] }
    const displaySessions = new Set()
    let nativeDisplayRows = 0
    const conversationReads = { complete: 0, windowed: 0, maxWindowRows: 0, earliestWindowStart: null }
    // Each native input stage call: the composer text it was given and its reply.
    const inputCalls = []
    let barrier = null
    let release = null
    let blocked = null
    let active = false
    let order = 0
    let blockTokenizer = false
    let reservationOnly = false
    let interceptDesktopNotification = false
    let captureModuleJson = false
    let captureAllChatsExport = false
    let captureAllChatsImport = false
    let allChatsSourceReads = 0
    let importSourceFilename = null
    let allChatsPluginReads = 0
    let duplicateSourceId = null
    let duplicateSourceBodyReads = 0
    const clone = value => value === undefined ? null : JSON.parse(JSON.stringify(value))
    const observed = new Set([
        'native_generation_host_init', 'native_generation_reserve_ollama', 'native_generation_execute',
        'native_generation_cancel', 'native_generation_status', 'native_generation_proof',
        'native_generation_capture_witness', 'native_generation_active', 'native_generation_stream',
        'native_generation_preview', 'native_generation_finish_reroll',
    ])
    const openedModuleDetail = (command, args, result) => {
        switch (command) {
            case 'opened_files_take': return { count: Array.isArray(result) ? result.length : null }
            case 'import_intake_classify': return { kinds: Array.isArray(result) ? result.map(item => item.kind) : null }
            case 'native_file_job_start': {
                if (args?.request?.importDestination !== 'moduleJson') return null
                const { displayName, kind, source } = args.request
                if (result?.jobId) moduleJobIds.add(result.jobId)
                return { jobId: result?.jobId, displayName, kind, sourceType: source?.type }
            }
            case 'native_file_job_prepared_content': {
                if (!moduleJobIds.has(args?.jobId)) return null
                const { format, casSessionId, nativeMapping, metadata, assets } = result ?? {}
                return { jobId: args.jobId, format, casSessionId, location: metadata?.location?.kind,
                    assetCount: assets?.length, mapping: nativeMapping?.outcome,
                    moduleId: nativeMapping?.module?.id, updateLineage: nativeMapping?.module?.updateLineage }
            }
            case 'asset_cas_job_seal_prepared_content':
                return moduleJobIds.has(args?.sessionId) ? { sessionId: args.sessionId } : null
            case 'asset_cas_job_release':
                return moduleJobIds.has(args?.sessionId) ? { sessionId: args.sessionId, outcome: args.outcome } : null
            case 'native_file_job_forget':
                return moduleJobIds.has(args?.jobId) ? { jobId: args.jobId } : null
        }
    }
    const moduleCommands = new Set(['opened_files_take', 'import_intake_classify', 'native_file_job_start',
        'native_file_job_prepared_content', 'asset_cas_job_seal_prepared_content', 'asset_cas_job_release', 'native_file_job_forget'])
    const reservationCommands = new Set(['pds_read_revision', 'pds_read_library_identity', 'pds_lww_binding_state',
        'native_generation_host_init', 'native_generation_reserve_ollama', 'native_generation_status', 'native_generation_cancel'])
    // A native command rejects with a code that the dialog about it does not show.
    const refusals = []
    const invoke = async (command, args, options) => {
        try { return await observe(command, args, options) }
        catch (error) {
            const code = String(error?.code ?? error?.message ?? error).slice(0, 160)
            const known = refusals.find(value => value.command === command && value.code === code)
            if (known) known.count++
            else if (refusals.length < 40) refusals.push({ command, code, count: 1, after: order })
            throw error
        }
    }
    const observe = async (command, args, options) => {
        if (reservationOnly && !reservationCommands.has(command)) throw new Error('ollama-ui:reservation-only-command-refused')
        if (blockTokenizer && command === 'tokenize_batch') throw new Error('Command tokenize_batch not found')
        if (!active) return original(command, args, options)
        if (command === 'render_display_resume') {
            const result = await original(command, args, options)
            if (args.reply?.kind === 'runScripts' && result?.step?.kind === 'scriptStep') displaySessions.add(args.session)
            if (result?.step?.kind === 'done' && displaySessions.delete(args.session)) nativeDisplayRows++
            return result
        }
        if (command === 'desktop_notify') {
            notifications.push(clone(args))
            if (interceptDesktopNotification) return undefined
        }
        if (duplicateSourceId !== null) {
            if (command === 'pds_duplicate_chat') {
                const { characterId, conversationId, expectedRevision, expectedLibraryIdentity, requestId } = args
                const attempt = { characterId, conversationId, expectedRevision, expectedLibraryIdentity, requestId, result: null }
                chatDuplicates.push(attempt)
                const result = await original(command, args, options)
                attempt.result = { revision: result?.revision, conversationId: result?.conversationId }
                return result
            }
            if ((command === 'pds_read_conversation' && args?.conversationId === duplicateSourceId)
                || (command === 'pds_read_conversation_window' && args?.query?.conversationId === duplicateSourceId)) {
                duplicateSourceBodyReads++
            }
        }
        const requestKind = args?.request?.kind
        const trackedJobs = requestKind === 'import-all-chats' && captureAllChatsImport ? allChatsImports
            : captureAllChatsExport && ['export-all-chats', 'export-chat', 'export-chat-txt'].includes(requestKind) ? allChatsExports : null
        if (command === 'native_file_job_start' && trackedJobs) {
            const { characterId, conversationId, expectedRevision, expectedGeneration, source, jobId: requestedJobId } = args.request
            const job = { characterId, conversationId, expectedRevision, keys: Object.keys(args.request).sort(), jobId: null, terminal: null }
            if (trackedJobs === allChatsExports) job.requestKind = requestKind
            if (requestKind === 'export-chat-txt') job.userName = args.request.userName
            if (trackedJobs === allChatsImports) Object.assign(job, { expectedGeneration, requestedJobId, sourceType: source?.type,
                sourceKeys: Object.keys(source ?? {}).sort(), waitingForActivation: false, finalizations: [] })
            trackedJobs.push(job)
            const result = await original(command, args, options)
            job.jobId = result?.jobId ?? null
            return result
        }
        if (captureAllChatsImport && command === 'native_file_job_all_chats_source') allChatsSourceReads++
        if (captureAllChatsImport && command === 'plugin:fs|read_file' && typeof args?.path === 'string'
            && args.path.replaceAll('\\', '/').split('/').at(-1) === importSourceFilename) allChatsPluginReads++
        if (captureAllChatsImport && command === 'native_file_job_finalize') {
            const job = allChatsImports.find(value => value.jobId === args?.jobId)
            if (job) {
                const finalization = { expectedRevision: args.expectedRevision, afterStaging: job.waitingForActivation, outcome: null }
                job.finalizations.push(finalization)
                const outcome = await original(command, args, options)
                finalization.outcome = outcome
                return outcome
            }
        }
        if ((captureAllChatsExport || captureAllChatsImport) && command === 'native_file_job_status' && args?.jobId) {
            const job = (captureAllChatsImport ? allChatsImports : allChatsExports).find(value => value.jobId === args.jobId)
            if (job) {
                const status = await original(command, args, options)
                if (captureAllChatsImport && status?.state === 'waitingForInput' && status.phase === 'awaiting-activation') {
                    job.waitingForActivation = true
                }
                if (!job.terminal && ['succeeded', 'failed', 'cancelled'].includes(status?.state)) {
                    const { revision, sourceBytes, sourceSha256, characterCount, presetCount, handoffPath } = status.result ?? {}
                    job.terminal = { state: status.state, kind: status.kind, errorCode: status.error?.code,
                        revision, sourceBytes, sourceSha256, characterCount, presetCount, hasHandoff: Boolean(handoffPath) }
                    if (captureAllChatsImport) Object.assign(job.terminal, { warningCodes: status.result?.warningCodes ?? [],
                        afterGrant: job.finalizations.some(entry => entry.outcome === 'requested') })
                }
                return status
            }
        }
        if (captureModuleJson && moduleCommands.has(command)) {
            const result = await original(command, args, options)
            const detail = openedModuleDetail(command, args, result)
            if (detail) openedModules.push({ command, ...detail })
            return result
        }
        // The native input stage's port delivers the `editinput` plugin handler call the same way.
        if (command === 'native_generation_host_exchange' || command === 'native_script_input_host_exchange') {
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
        if (command === 'pds_read_conversation') {
            conversationReads.complete += 1
            if (args?.conversationId && chatDuplicates.some(attempt => attempt.result?.conversationId === args.conversationId)) {
                duplicateDestinationReads.complete += 1
            }
        }
        if (command === 'pds_read_conversation_window') {
            conversationReads.windowed += 1
            const targetId = args?.query?.conversationId
            const readsDuplicate = targetId && chatDuplicates.some(attempt => attempt.result?.conversationId === targetId)
            if (readsDuplicate) duplicateDestinationReads.windowed += 1
            const result = await original(command, args, options)
            const rows = result?.value.messages.length ?? 0
            if (readsDuplicate) duplicateDestinationReads.maxWindowRows = Math.max(duplicateDestinationReads.maxWindowRows, rows)
            const start = result?.value.startIndex
            conversationReads.maxWindowRows = Math.max(conversationReads.maxWindowRows, rows)
            if (rows && Number.isSafeInteger(start)) {
                conversationReads.earliestWindowStart = Math.min(conversationReads.earliestWindowStart ?? start, start)
            }
            return result
        }
        if (command === 'native_script_input') {
            const call = { text: args?.request?.text ?? null, historyWindow: clone(args?.request?.historyWindow), state: 'pending', reply: null }
            inputCalls.push(call)
            try {
                const result = await original(command, args, options)
                Object.assign(call, { state: 'resolved', reply: clone(result) })
                return result
            } catch (error) {
                call.state = 'rejected'
                throw error
            }
        }
        if (!observed.has(command)) return original(command, args, options)
        const event = { command, state: 'pending', result: null, invocationOrder: ++order, completionOrder: null }
        if (command === 'native_generation_reserve_ollama') {
            const intent = args?.request?.intent
            const kind = intent?.kind
            event.intentKind = kind === 'ordinary' || kind === 'continue' ? kind : null
            if (kind === 'continue' && Number.isFinite(intent.usedContinueTokens)) {
                event.autoContinue = { usedContinueTokens: intent.usedContinueTokens, parentTicket: clone(intent.parentTicket) }
            }
            const multiplier = args?.request?.historyWindow?.multiplier
            event.historyWindowMultiplier = Number.isFinite(multiplier) ? multiplier : null
        }
        if (command === 'native_generation_finish_reroll') {
            event.rerollRequest = { ticket: clone(args?.request?.ticket), action: args?.request?.action }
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
            if (command === 'native_generation_preview') {
                // A body preview holds the provider key, so only the reply's shape is kept.
                event.previewReply = Object.keys(result ?? {})[0] ?? null
            } else if (command === 'native_generation_finish_reroll') {
                event.result = { kind: result?.kind, revision: result?.revision }
            } else if (command !== 'native_generation_host_init' && command !== 'native_generation_capture_witness') {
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
        'pds_read_character', 'pds_query_conversations', 'pds_read_conversation', 'pds_read_revision', 'pds_read_root_selection',
        'pds_read_library_identity',
        'pds_hypa_embedding_usage',
        'native_generation_status', 'native_generation_proof', 'native_generation_active',
        'ollama_ui_arm', 'ollama_ui_snapshot', 'ollama_ui_release', 'ollama_ui_retire',
    ])
    return Object.freeze({
        invoke,
        blockTokenizeBatch() { blockTokenizer = true },
        restrictToReservation() { reservationOnly = true },
        inspect(command, args) {
            if (!inspectionCommands.has(command)) throw new Error('ollama-ui:inspection-command-refused')
            return original(command, args)
        },
        begin({ captureNotifications = false, captureOpenedModule = false,
            captureAllChatsExport: watchAllChatsExport = false, allChatsImportFilename = null, duplicateChatSource = null } = {}) {
            if (active || blocked) throw new Error('ollama-ui:witness-active')
            events.length = 0
            generationEnds.length = 0
            notifications.length = 0
            interceptDesktopNotification = captureNotifications
            openedModules.length = 0
            moduleJobIds.clear()
            captureModuleJson = captureOpenedModule
            captureAllChatsExport = watchAllChatsExport
            allChatsExports.length = 0
            captureAllChatsImport = allChatsImportFilename !== null
            importSourceFilename = allChatsImportFilename
            allChatsImports.length = 0
            allChatsSourceReads = 0
            allChatsPluginReads = 0
            duplicateSourceId = duplicateChatSource
            duplicateSourceBodyReads = 0
            chatDuplicates.length = 0
            duplicateDestinationReads.complete = 0
            duplicateDestinationReads.windowed = 0
            duplicateDestinationReads.maxWindowRows = 0
            pluginCalls.count = 0
            displaySessions.clear()
            nativeDisplayRows = 0
            pluginCalls.delivered.length = 0
            conversationReads.complete = 0
            conversationReads.windowed = 0
            conversationReads.maxWindowRows = 0
            conversationReads.earliestWindowStart = null
            inputCalls.length = 0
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
        snapshot() { return clone({ events, generationEnds, notifications, openedModules, allChatsExports, allChatsImports,
            allChatsSourceReads, allChatsPluginReads, chatDuplicates, duplicateSourceBodyReads, duplicateDestinationReads,
            blocked, active, conversationReads, nativeDisplayRows, pluginCalls, inputCalls, refusals }) },
        end() {
            if (blocked || barrier) throw new Error('ollama-ui:unresolved-barrier')
            active = false
            return clone({ events, generationEnds, notifications, openedModules, allChatsExports, allChatsImports,
                allChatsSourceReads, allChatsPluginReads, chatDuplicates, duplicateSourceBodyReads, duplicateDestinationReads,
                blocked, active, conversationReads, nativeDisplayRows, pluginCalls, inputCalls })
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
