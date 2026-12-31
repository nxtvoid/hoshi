import claude from '../../../../crates/hoshi-ui/assets/brand/claude.svg?raw'
import codex from '../../../../crates/hoshi-ui/assets/brand/codex.svg?raw'
import copilot from '../../../../crates/hoshi-ui/assets/brand/copilot.svg?raw'

const marks = { claude, codex, copilot }

export type Agent = keyof typeof marks | 'antigravity'

export function markOf(agent: keyof typeof marks): string {
  return marks[agent].replaceAll('"black"', '"currentColor"')
}
