import { test, expect } from './fixture'

for (const removedFirst of [false, true]) test(`a longer last message keeps the reading place at the end of the chat (removed first: ${removedFirst})`, async ({ page }) => {
    const errors: string[] = []
    page.on('pageerror', error => errors.push(error.message))
    await page.setViewportSize({ width: 800, height: 700 })
    await page.goto('/chatPlace.html')
    const last = page.locator('[data-message="29"]')
    await expect(last).toHaveText('300')
    const top = (index: number) => page.locator(`[data-message="${index}"]`).evaluate(element => element.getBoundingClientRect().top)
    // A turn of the wheel up and down ends the time in which the list stays at its end by itself.
    await page.mouse.move(400, 300)
    await page.mouse.wheel(0, -200)
    await expect.poll(() => page.evaluate(() => window.chatPlace.list.scrollTop)).toBeLessThan(-100)
    await page.mouse.wheel(0, 400)
    await expect.poll(() => page.evaluate(() => window.chatPlace.list.scrollTop)).toBe(0)
    // The event of a scroll comes with the next frame.
    await page.evaluate(() => new Promise(done => requestAnimationFrame(() => requestAnimationFrame(done))))
    const place = await top(28)
    if (removedFirst) {
        await page.evaluate(() => window.chatPlace.replaceLast('reply'))
        await expect(last).toHaveCount(0)
    }
    await page.evaluate(() => window.chatPlace.replaceLast('reply', 900))
    await expect(last).toHaveText('900')
    await expect.poll(async () => Math.abs(await top(28) - place)).toBeLessThan(1)
    expect(errors).toEqual([])
})
