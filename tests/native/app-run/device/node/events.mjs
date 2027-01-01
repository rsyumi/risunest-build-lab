export class EventEmitter {
    #called = new Map()
    on(name, run) { this.#called.set(name, [...(this.#called.get(name) ?? []), { run }]); return this }
    once(name, run) { this.#called.set(name, [...(this.#called.get(name) ?? []), { run, once: true }]); return this }
    off(name, run) { this.#called.set(name, (this.#called.get(name) ?? []).filter(entry => entry.run !== run)); return this }
    emit(name, ...values) {
        const entries = this.#called.get(name) ?? []
        this.#called.set(name, entries.filter(entry => !entry.once))
        for (const { run } of entries) run.apply(this, values)
        return entries.length > 0
    }
}
export const once = (emitter, name) => new Promise(resolve => emitter.once(name, (...values) => resolve(values)))
export default EventEmitter
