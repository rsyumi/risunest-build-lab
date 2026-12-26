import assert from 'node:assert/strict'
import { performance } from 'node:perf_hooks'
import { setTimeout as delay } from 'node:timers/promises'
import { queryWindowsProcessMemory } from '../../../benchmarks/phase3/tauri-cdp.mjs'
import { until } from './driver.mjs'

const sampleIntervalMs = 250
const baselineMs = 3000
const sendTimeoutMs = 45_000

async function readRendererHeap(page, timeoutMs) {
    const value = await page.send('Runtime.getHeapUsage', {}, timeoutMs).catch(() => null)
    return Number.isFinite(value?.usedSize) ? value.usedSize : null
}

export async function startRendererHeapObservation(page) {
    const baseline = await readRendererHeap(page, 1000)
    const intervalMs = 100
    const stop = new AbortController()
    let samples = 0
    let unavailableSamples = 0
    let peak = null
    const sampling = (async () => {
        while (!stop.signal.aborted) {
            await delay(intervalMs, null, { signal: stop.signal })
            const usedBytes = await readRendererHeap(page, 1000)
            if (stop.signal.aborted) return
            if (usedBytes === null) unavailableSamples++
            else {
                samples++
                peak = Math.max(peak ?? 0, usedBytes)
            }
        }
    })().catch(error => { if (error.name !== 'AbortError') throw error })
    return async () => {
        stop.abort()
        await sampling
        return {
            metric: 'CDP Runtime.getHeapUsage usedSize',
            intervalMs, baselineBytes: baseline, peakSampledBytes: peak, samples, unavailableSamples,
        }
    }
}

async function captureMemory(page, browser, appPid) {
    const started = performance.now()
    const heap = readRendererHeap(page).then(bytes => ({ at: performance.now(), bytes }))
    const processInfo = await browser?.send('SystemInfo.getProcessInfo').catch(() => null)
    const renderers = (processInfo?.processInfo ?? []).filter(entry => entry.type === 'renderer'
        && Number.isSafeInteger(entry.id) && entry.id > 0)
    const rendererPid = renderers.length === 1 ? renderers[0].id : null
    const rows = await queryWindowsProcessMemory(rendererPid === null ? [appPid] : [appPid, rendererPid]).catch(() => [])
    const renderer = rows.find(row => row.pid === rendererPid)
    const app = rows.find(row => row.pid === appPid)
    return {
        started, processAt: performance.now(), heap: await heap, rendererPid,
        rendererPrivateBytes: renderer?.privateBytes ?? null,
        rendererWorkingSetBytes: renderer?.workingSetBytes ?? null,
        appPrivateBytes: app?.privateBytes ?? null,
    }
}

function maximum(values) {
    const samples = values.filter(Number.isFinite)
    return { bytes: samples.length ? Math.max(...samples) : null, samples: samples.length }
}

function summarizeMemory(samples, sentAt, visibleAt) {
    const before = samples.filter(sample => sample.processAt < sentAt)
    const during = samples.filter(sample => sample.started >= sentAt && sample.processAt <= visibleAt)
    const relevant = samples.filter(sample => sample.started <= visibleAt)
    const rendererPids = new Set(relevant.map(sample => sample.rendererPid).filter(pid => pid !== null))
    const renderer = rendererPids.size === 1 ? relevant.filter(sample => sample.rendererPid !== null) : []
    const rendererBefore = renderer.filter(sample => before.includes(sample))
    const rendererDuring = renderer.filter(sample => during.includes(sample))
    return {
        cadenceTargetMs: sampleIntervalMs,
        baselineWindowMs: baselineMs,
        rendererPid: rendererPids.size === 1 ? [...rendererPids][0] : null,
        rendererPrivateBytes: {
            baseline: maximum(rendererBefore.map(sample => sample.rendererPrivateBytes)),
            peak: maximum(rendererDuring.map(sample => sample.rendererPrivateBytes)),
        },
        rendererWorkingSetBytes: {
            baseline: maximum(rendererBefore.map(sample => sample.rendererWorkingSetBytes)),
            peak: maximum(rendererDuring.map(sample => sample.rendererWorkingSetBytes)),
        },
        rendererUnavailable: rendererPids.size !== 1 ? 'No single renderer PID attributable to this isolated WebView' : null,
        rendererV8HeapPeak: maximum(samples.filter(sample => sample.started >= sentAt && sample.heap.at <= visibleAt)
            .map(sample => sample.heap.bytes)),
        appPrivateBytesPeak: maximum(during.map(sample => sample.appPrivateBytes)),
    }
}

async function measureClockOffset(page) {
    let best
    for (let attempt = 0; attempt < 3; attempt++) {
        const before = performance.now()
        const pageTime = await page.evaluate('performance.now()')
        const uncertainty = (performance.now() - before) / 2
        if (!best || uncertainty < best.uncertainty) best = { offset: before + uncertainty - pageTime, uncertainty }
    }
    return best
}

export async function measureHistorySend({ page, browser, appPid, reply, firstRequestAt }) {
    const samples = []
    const stopping = new AbortController()
    const sampling = (async () => {
        try {
            while (!stopping.signal.aborted) {
                const sample = await captureMemory(page, browser, appPid)
                samples.push(sample)
                await delay(Math.max(0, sample.started + sampleIntervalMs - performance.now()), null, { signal: stopping.signal })
            }
        } catch (error) {
            if (error.name !== 'AbortError') throw error
        }
    })()
    let timing
    let clock
    try {
        await delay(baselineMs)
        clock = await measureClockOffset(page)
        const sent = await page.evaluate(`(() => {
            const button = document.querySelector('.button-icon-send:not(:disabled)')
            if (!button?.getClientRects().length) throw new Error('ollama-ui:measured-Send-unavailable')
            button.scrollIntoView({block:'center'})
            const observation = globalThis.__risunestMeasuredSend = { sent: null, visible: null, outputId: null }
            let replyRow = null
            const viewport = new IntersectionObserver(entries => {
                const visible = entries.some(entry => entry.target === replyRow && entry.isIntersecting
                    && entry.intersectionRect.width > 0 && entry.intersectionRect.height > 0)
                if (!visible || !replyRow?.innerText.includes(${JSON.stringify(reply)})) return
                observation.visible = performance.now()
                observation.outputId = replyRow.dataset.chatId
                changes.disconnect()
                viewport.disconnect()
            })
            const changes = new MutationObserver(() => {
                const row = [...document.querySelectorAll('[data-chat-id]')].find(element =>
                    element.innerText.includes(${JSON.stringify(reply)}))
                if (row === replyRow) return
                if (replyRow) viewport.unobserve(replyRow)
                replyRow = row
                if (replyRow) viewport.observe(replyRow)
            })
            changes.observe(document.body, { subtree: true, childList: true, characterData: true, attributes: true })
            observation.sent = performance.now()
            button.click()
            return observation.sent
        })()`)
        timing = await until(() => page.evaluate('globalThis.__risunestMeasuredSend'), value => value?.outputId,
            'measured visible reply', sendTimeoutMs)
        assert.equal(timing.sent, sent)
    } finally {
        stopping.abort()
        await sampling
    }
    const sentAt = timing.sent + clock.offset
    const visibleAt = timing.visible + clock.offset
    const requestAt = firstRequestAt()
    assert.ok(Number.isFinite(requestAt) && requestAt >= sentAt - clock.uncertainty
        && requestAt <= visibleAt + clock.uncertainty, 'One real fixture request occurred between Send and visible reply')
    return {
        outputId: timing.outputId,
        timingMs: {
            sendToRequest: Math.round(requestAt - sentAt),
            sendToRequestClockUncertainty: Math.ceil(clock.uncertainty),
            sendToVisibleReply: Math.round(timing.visible - timing.sent),
        },
        memory: summarizeMemory(samples, sentAt, visibleAt),
    }
}
