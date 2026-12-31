import '../../src/styles.css'
import { applyImageDimensionHints, bindImageReservations } from '../../src/ts/process/files/imageGeometryRender'
import { reconcileChatViewportChildren } from '../../src/ts/chatViewportDom'
import { createDomScreenshotEncoder } from '../../src/ts/chatScreenshotCapture'
import { finishContentMeasurement, hasSkippedAutoContent, measureAutoContent } from '../../src/ts/chatContentVisibility'

export const chatRendering = { applyImageDimensionHints, bindImageReservations, reconcileChatViewportChildren, createDomScreenshotEncoder, finishContentMeasurement, hasSkippedAutoContent, measureAutoContent }
declare global { interface Window { chatRendering: typeof chatRendering } }
window.chatRendering = chatRendering
