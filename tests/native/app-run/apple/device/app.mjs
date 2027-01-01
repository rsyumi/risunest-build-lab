import assert from 'node:assert/strict'
import { mkdirSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { AppleApp } from '../app.mjs'

/** The app on the phone that the driver itself runs on. Its build holds the library of `bridge.m`, and the test runner starts and ends it. */
export class DeviceApp extends AppleApp {
    /** A reading of the system goes through the app, so it is asked less often than from outside. */
    sampleMs = 1_000

    constructor(options) {
        super({ ...options, data: '' })
        this.endedFromOutside = true
    }

    /** The first start of a run empties the folder of the app, which is what a new profile is elsewhere. */
    spawn({ RUST_BACKTRACE, RISUNEST_APP_RUN_PORT }) {
        globalThis.native.app('launch', this.binary, JSON.stringify({ RUST_BACKTRACE, RISUNEST_APP_RUN_PORT, ...(this.launches === 1 ? { RISUNEST_APP_RUN_FRESH: '1' } : {}) }))
        return { pid: 0 }
    }

    /** The end of the connection is the end of the app. */
    ended() { return new Promise(accept => { this.gone = accept }) }

    async attach(socket) {
        socket.on('close', () => this.gone({ code: 0 }))
        await super.attach(socket)
    }

    checkRoots(roots) { assert.match(roots.data, /\/Containers\/Data\/Application\//) }

    /** The driver cannot read the folder of the app, so it keeps the app's own log whenever it asks for what the page noted. */
    async collect() {
        const noted = await super.collect()
        mkdirSync(this.output, { recursive: true })
        writeFileSync(join(this.output, 'risunest.log'), await this.act('log'))
        return noted
    }

    /** `system` is the memory of the whole phone that no file backs. The pages are there where WebKit tells of them. */
    async usage() {
        const { app, pages, rest, system, available } = await this.act('usage')
        const sum = list => list.reduce((sum, { now, peak = now, cpuMs }) => ({ mb: sum.mb + now / 1e6, peakMb: sum.peakMb + peak / 1e6, cpuMs: sum.cpuMs + cpuMs }), { mb: 0, peakMb: 0, cpuMs: 0 })
        if (app.startedAt) this.launchedAt = app.startedAt
        return { app: { ...sum([app]), writtenMb: app.written / 1e6, toDiskMb: app.toDisk / 1e6, availableMb: available / 1e6 }, page: { ...sum(pages), pid: pages[0]?.pid }, rest: sum(rest), system: { mb: system / 1e6 } }
    }
    async heap() { return { usedSize: Math.round((await this.usage()).page.mb * 1e6) } }
    async memory() { return Object.fromEntries(Object.entries(await this.usage()).map(([name, { mb, peakMb }]) => [name, { mb: Math.round(mb), peakMb: Math.round(peakMb) }])) }

    /** A phone tells an app nothing of the pages of its web view. WebKit writes what such a page held to the log of the system when the app leaves the screen, under the process named here. */
    async tellPages() {
        const { app: { pid } } = await this.act('usage')
        this.background()
        await delay(3_000)
        this.foreground()
        await delay(1_000)
        return { pid }
    }

    /** The driver gives no finger, so the page is told of one and the list moves, or gets the text as an edit. */
    send(method, params) {
        if (method === 'Input.insertText') return this.evaluate(text => document.execCommand('insertText', false, text), params.text)
        if (method !== 'Input.dispatchMouseEvent') return super.send(method, params)
        return this.evaluate(top => {
            const list = document.querySelector('.default-chat-screen')
            list.dispatchEvent(new Event('touchmove', { bubbles: true }))
            list.scrollBy({ top, behavior: 'instant' })
        }, params.deltaY)
    }

    /** As on a simulator. */
    async drag(deltaY) {
        const point = await this.evaluate(() => {
            const list = document.querySelector('.default-chat-screen'), { left, top, width, height } = list.getBoundingClientRect()
            list.dispatchEvent(new Event('touchmove', { bubbles: true }))
            return { x: left + width / 2, y: top + height / 2 }
        })
        await this.act('drag', { ...point, deltaY })
        await delay(200)
    }

    askToClose() {
        this.background()
        setTimeout(() => this.kill(), 3_000)
    }
    background() { globalThis.native.app('home', this.binary, '') }
    foreground() { globalThis.native.app('activate', this.binary, '') }
    kill() { if (this.child) globalThis.native.app('terminate', this.binary, '') }
}
