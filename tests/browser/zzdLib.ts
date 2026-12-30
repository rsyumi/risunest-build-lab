import { test, type Page } from '@playwright/test'
import { log, V } from './zzLib'
export const base = V.startsWith('base')
export const say = (kind: string) => (scene: string, value: any) => log({ kind, engine: test.info().project.name, scene, ...value })
/** What a row can keep of the time in which it waited. */
export const left = (page: Page) => page.evaluate(() => { const rows = [...document.querySelectorAll<HTMLElement>('.chat-message-container')], n = (f: (r: HTMLElement) => any) => rows.filter(f).length
    return { rows: rows.length, pending: n(r => r.dataset.chatHeightPending), mount: n(r => r.dataset.chatMountPending), inert: n(r => r.inert), aria: n(r => r.hasAttribute('aria-hidden')), measuring: n(r => r.dataset.chatMeasuringContent), marks: document.querySelectorAll('[data-chat-measure-auto]').length, min: n(r => r.style.minHeight), direct: (window as any).zzDirect ?? null } })
