import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

export const testPath = (moduleUrl: string, relative = '.') => resolve(dirname(fileURLToPath(moduleUrl)), relative)
