const wait = (ms, value) => new Promise(resolve => setTimeout(resolve, ms, value))
export { wait as setTimeout }
