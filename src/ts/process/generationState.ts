import { get, writable, type Readable, type Writable } from 'svelte/store'
import { isLibraryFileOperationReserved } from '../storage/libraryFileOperation'
import { createRegexTimeoutScope, type RegexTimeoutScope } from './regexTimeoutScope'

interface GenerationOwner {
    regexScope: RegexTimeoutScope
    characterId?: string
    conversationId?: string
    nativeNavigationOwner?: symbol
    nativeSend?: { characterId: string, conversationId: string }
}
let activeReservation: GenerationOwner | null = null
const doingChatState = writable(false)
const generationCancellationState = writable<(() => void) | null>(null)
export const generationCancellation = { subscribe: generationCancellationState.subscribe }
export const doingChat: Writable<boolean> = {
    subscribe: doingChatState.subscribe,
    set(busy) {
        if (!busy && activeReservation) return
        doingChatState.set(busy)
    },
    update(updater) {
        doingChat.set(updater(get(doingChatState)))
    },
}

/** Keeps a reserved generation running after the app leaves the screen. */
export interface GenerationBackground {
    /** Aborts when the platform's background allowance expires. */
    readonly signal: AbortSignal
    progress(completed: number): void
    settle(success: boolean): void
    /** True once after expiry, so nested sends show one interrupted notice. */
    takeExpiry(): boolean
    end(): Promise<void>
}

export interface GenerationReservation {
    readonly origin?: 'plugin-v3' | 'earlier-page'
    readonly regexScope?: RegexTimeoutScope
    readonly background?: GenerationBackground
    isCurrent(): boolean
    release(options?: { preserveBusy?: boolean }): void
}

export const isGenerationReserved = () => activeReservation !== null

export const isNativeGenerationNavigationAllowed = () => activeReservation?.nativeNavigationOwner !== undefined

const nativeNavigationState = writable(false)
const publishNativeNavigation = () => nativeNavigationState.set(isNativeGenerationNavigationAllowed())
/** `isNativeGenerationNavigationAllowed` for the screens that follow it. */
export const nativeGenerationNavigation: Readable<boolean> = { subscribe: nativeNavigationState.subscribe }

/** Called only after native preparation commits have been adopted and the save pause ends. */
export function allowNativeGenerationNavigation(reservation: GenerationReservation): () => void {
    const token = activeReservation
    if (!token || !reservation.isCurrent()) return () => {}
    const owner = Symbol('native-generation-navigation')
    token.nativeNavigationOwner = owner
    publishNativeNavigation()
    return () => {
        if (activeReservation !== token || token.nativeNavigationOwner !== owner) return
        delete token.nativeNavigationOwner
        publishNativeNavigation()
    }
}

let startedSends = 0

/**
 * Whether a send has started since this call and still runs. It goes to the chat on the screen, so what was
 * asked to open before ends without effect. A send of an earlier page takes no such chat.
 */
export function watchForSend(): () => boolean {
    const before = startedSends
    return () => startedSends !== before && get(doingChatState)
}

export const isNavigationClosedByGeneration = () => get(doingChatState) && !isNativeGenerationNavigationAllowed()

const NAVIGATION_REOPEN_WAIT_MS = 5_000
let waitingSwitches = 0

/** A switch waits for navigation to open again. A newer click takes its place instead of being refused. */
export const isSwitchWaitingForGeneration = () => waitingSwitches > 0
export const isNavigationRefusedByGeneration = () => isNavigationClosedByGeneration() && !isSwitchWaitingForGeneration()

/**
 * The end of a native reply closes navigation until its send is released. A switch that began before waits
 * for that instead of getting lost. False when it is no longer current or navigation stays closed.
 */
export async function navigationReopened(isCurrent: () => boolean, waitMs = NAVIGATION_REOPEN_WAIT_MS): Promise<boolean> {
    const end = Date.now() + waitMs
    waitingSwitches++
    try {
        while (isCurrent() && isNavigationClosedByGeneration()) {
            if (Date.now() >= end) return false
            await new Promise(resolve => setTimeout(resolve, 20))
        }
        return isCurrent()
    } finally { waitingSwitches-- }
}

/** The reserved generation runs in the app core, from its preparation to its last automatic Continue. */
export function noteNativeSend({ characterId, conversationId }: { characterId: string, conversationId: string }): void {
    if (activeReservation) activeReservation.nativeSend = { characterId, conversationId }
}

export const isNativeSendReserved = (characterId: string, conversationId: string) =>
    activeReservation?.nativeSend?.characterId === characterId && activeReservation.nativeSend.conversationId === conversationId

/** Whether the running generation may write into the conversation. Only a native send names the one it answers. */
export const isGenerationIn = (characterId: string, conversationId: string) => get(doingChatState) &&
    (!activeReservation?.nativeSend || isNativeSendReserved(characterId, conversationId))

/** Waits until no native send, of this page or an earlier one, is reserved any more, or for `waitMs`. */
export async function nativeGenerationReleased(waitMs: number): Promise<void> {
    const end = Date.now() + waitMs
    while ((activeReservation?.nativeSend || isNativeGenerationNavigationAllowed()) && Date.now() < end) {
        await new Promise(resolve => setTimeout(resolve, 20))
    }
}

/** Waits until the reservation of a native send into the conversation is released. */
export async function nativeSendReleased(characterId: string, conversationId: string): Promise<void> {
    while (isNativeSendReserved(characterId, conversationId)) {
        await new Promise<void>(resolve => {
            let subscribed = false
            const stop = doingChat.subscribe(() => {
                if (!subscribed) return
                stop()
                resolve()
            })
            subscribed = true
        })
    }
}

export function bindGenerationRegexOwner(reservation: GenerationReservation, characterId: string, conversationId: string | undefined): void {
    if (!reservation.isCurrent() || !activeReservation) return
    activeReservation.characterId = characterId
    activeReservation.conversationId = conversationId
}

export function getGenerationRegexScope(characterId: string, conversationId: string | undefined): RegexTimeoutScope | undefined {
    return activeReservation?.characterId === characterId && activeReservation?.conversationId === conversationId
        ? activeReservation.regexScope : undefined
}

let startBackground: (() => GenerationBackground) | undefined
export function setGenerationBackground(start: (() => GenerationBackground) | undefined): void {
    startBackground = start
}

/** The caller's cancellation joined with background expiry. */
export function joinGenerationSignal(caller: AbortSignal | undefined, background: AbortSignal | undefined) {
    if (!background || !caller) return { signal: caller ?? background, release() {} }
    const controller = new AbortController()
    const abortCaller = () => controller.abort(caller.reason)
    const abortBackground = () => controller.abort(background.reason)
    if (caller.aborted) abortCaller()
    else if (background.aborted) abortBackground()
    caller.addEventListener('abort', abortCaller, { once: true })
    background.addEventListener('abort', abortBackground, { once: true })
    return {
        signal: controller.signal,
        release() {
            caller.removeEventListener('abort', abortCaller)
            background.removeEventListener('abort', abortBackground)
        },
    }
}

export function reserveGeneration(cancel?: () => void, origin?: GenerationReservation['origin']): GenerationReservation | null {
    if (activeReservation || get(doingChat) || isLibraryFileOperationReserved()) return null
    const token: GenerationOwner = { regexScope: createRegexTimeoutScope() }
    activeReservation = token
    if (origin !== 'earlier-page') startedSends++
    // Begins while the app is still on screen, before the input phase runs.
    const background = startBackground?.()
    let released = false
    let cancelled = false
    generationCancellationState.set(cancel ? () => {
        if (released || cancelled || activeReservation !== token) return
        cancelled = true
        cancel()
    } : null)
    doingChat.set(true)
    return {
        origin,
        background,
        regexScope: token.regexScope,
        isCurrent: () => !released && activeReservation === token,
        release(options) {
            if (released) return
            released = true
            void background?.end()
            if (activeReservation !== token) return
            activeReservation = null
            publishNativeNavigation()
            generationCancellationState.set(null)
            if (!options?.preserveBusy) doingChat.set(false)
        },
    }
}
