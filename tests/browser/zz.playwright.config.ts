import { defineConfig } from '@playwright/test'
const port = process.env.ZZ_PORT ?? '4391'
const origin = `http://127.0.0.1:${port}`
export default defineConfig({
    testDir: '.', testMatch: 'zz*.browser.spec.ts', workers: Number(process.env.ZZ_WORKERS ?? 3), fullyParallel: true, retries: 0, timeout: 900_000, reporter: 'line',
    outputDir: '../../.tmp/test-results/zz',
    projects: [{ name: 'chromium', use: { browserName: 'chromium' } }, { name: 'webkit', use: { browserName: 'webkit' } }],
    use: { headless: true, baseURL: origin, serviceWorkers: 'block', viewport: { width: 800, height: 700 } },
    webServer: { command: `pnpm exec vite preview --mode agent --config zz.vite.config.ts --host 127.0.0.1 --port ${port} --strictPort`, url: `${origin}/zzProbe.html`, reuseExistingServer: false },
})
