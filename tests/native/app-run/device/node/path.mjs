export const sep = '/'
export function normalize(path) {
    const parts = []
    for (const part of path.split('/')) {
        if (part === '..' && parts.length && parts.at(-1) !== '..') parts.pop()
        else if (part && part !== '.') parts.push(part)
    }
    return `${path.startsWith('/') ? '/' : ''}${parts.join('/')}` || '.'
}
export const join = (...parts) => normalize(parts.filter(Boolean).join('/'))
export const isAbsolute = path => path.startsWith('/')
export const resolve = (...parts) => normalize(parts.reduce((whole, part) => !part ? whole : isAbsolute(part) ? part : `${whole}/${part}`, process.cwd()))
export const dirname = path => path.replace(/\/[^/]*\/*$/, '') || (path.startsWith('/') ? '/' : '.')
export const basename = (path, end = '') => { const name = path.replace(/\/+$/, '').split('/').at(-1); return end && name.endsWith(end) ? name.slice(0, -end.length) : name }
export const extname = path => /[^/](\.[^./]*)$/.exec(path)?.[1] ?? ''
