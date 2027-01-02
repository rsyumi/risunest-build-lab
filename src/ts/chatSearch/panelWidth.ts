import { getDeviceMarkers } from '../storage/deviceMarkers'

const WIDTH_KEY = 'risuNestChatSearchWidth'
const LEAST_WIDTH = 280
const MOST_WIDTH = 560
// The chat keeps about the width of a phone, which card designs have to fit already.
const LEAST_CHAT_WIDTH = 360

export const DEFAULT_PANEL_WIDTH = 352
/** The narrowest chat screen with room for the panel beside the chat. */
export const LEAST_DOCKED_WIDTH = LEAST_WIDTH + LEAST_CHAT_WIDTH

export function fitPanelWidth(width: number, screenWidth: number): number {
    return Math.round(Math.max(LEAST_WIDTH, Math.min(width, MOST_WIDTH, screenWidth - LEAST_CHAT_WIDTH)))
}

export function readPanelWidth(): number {
    const width = Number(getDeviceMarkers().getItem(WIDTH_KEY))
    return width >= LEAST_WIDTH && width <= MOST_WIDTH ? width : DEFAULT_PANEL_WIDTH
}

export function keepPanelWidth(width: number): void {
    if (width === DEFAULT_PANEL_WIDTH) getDeviceMarkers().removeItem(WIDTH_KEY)
    else getDeviceMarkers().setItem(WIDTH_KEY, String(width))
}
