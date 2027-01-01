// Modules whose users do not run on a phone, but are in the same bundle.
const missing = () => { throw new Error('not available on a phone') }
export const createServer = missing, request = missing, createInterface = missing
export class DatabaseSync { constructor() { missing() } }
export const tmpdir = () => '/data/local/tmp'
export const homedir = tmpdir, availableParallelism = () => 1
// `files.mjs` reads the files that the app exports.
export const charxModule = missing, pngCard = missing, pngChunks = missing, risupPreset = missing
export default {}
/** The apps and sessions of computers and of Apple's phones, and the emulator. */
export class MacApp {}
export class SimulatorApp {}
export class DeviceApp {}
export class LinuxApp {}
export class SyncSession {}
export const syncGroups = [], androidTarget = missing
