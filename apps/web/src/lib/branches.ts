import { CELL, still, tokenOf, whileVisible } from './pixels'

/** The middle of each thread's row in the capture, in cells. The last one works on main. */
const ROWS = [37, 51, 65, 79]
/** Where each branch leaves main, as a share of the way to the capture. */
const FORKS = [0.22, 0.46, 0.7]
const CORNER = 3
const GROW_MS = 1800
const PULSE_TAIL = 9
const PULSE_CELLS_PER_SECOND = 26
/** Cells between two pulses of one line, at least. */
const PULSE_EVERY = 110
/** With less room than this, in cells, the branches would be a smudge. */
const MIN_WIDTH = 12

type Cell = { x: number; y: number }

/** Each thread's line to the capture: main's own, straight, and the branches that leave it. */
function linesTo(width: number): Cell[][] {
  const main = ROWS[ROWS.length - 1]
  const branches = FORKS.map((share, i) => {
    const from = Math.round(width * share)
    const row = ROWS[i]
    const cells: Cell[] = []
    for (let x = 0; x <= from - CORNER; x++) cells.push({ x, y: main })
    for (let i = 1; i < CORNER; i++) {
      cells.push({ x: from - CORNER + i, y: main - i + 1 })
    }
    for (let y = main - CORNER + 1; y >= row + CORNER - 1; y--) {
      cells.push({ x: from, y })
    }
    for (let i = 1; i < CORNER; i++) {
      cells.push({ x: from + i, y: row + CORNER - 1 - i })
    }
    for (let x = from + CORNER; x < width; x++) cells.push({ x, y: row })
    return cells
  })
  return [
    ...branches,
    Array.from({ length: width }, (_, x) => ({ x, y: main }))
  ]
}

function start(canvas: HTMLCanvasElement) {
  const room = canvas.parentElement!
  const context = canvas.getContext('2d')!
  const color = tokenOf(canvas, '--star')
  const main = ROWS[ROWS.length - 1]
  let lines: Cell[][] = []

  const dot = ({ x, y }: Cell, alpha: number, size = 1) => {
    context.globalAlpha = alpha * Math.min(1, (x + 1) / 10)
    const before = (size - 1) / 2
    context.fillRect(x - before, y - before, size, size)
  }

  const draw = (elapsed: number) => {
    context.clearRect(0, 0, canvas.width, canvas.height)
    if (lines.length === 0) return
    const grown = 1 - (1 - Math.min(1, elapsed / GROW_MS)) ** 3
    lines.forEach((cells, line) => {
      const own = line === lines.length - 1
      const shown = Math.floor(cells.length * grown)
      for (const cell of cells.slice(0, shown)) {
        if (own || cell.y !== main) dot(cell, own ? 0.6 : 0.38)
      }
      if (shown < cells.length) return
      dot(cells[cells.length - 3], 1, 3)
      if (still) return
      const travelled =
        ((elapsed - GROW_MS) / 1000) * PULSE_CELLS_PER_SECOND - line * 31
      const head =
        Math.floor(travelled) % Math.max(PULSE_EVERY, cells.length + PULSE_TAIL)
      if (travelled < 0) return
      for (let i = 0; i < PULSE_TAIL; i++) {
        const cell = cells[head - i]
        if (cell) dot(cell, (1 - i / PULSE_TAIL) ** 2, i === 0 ? 3 : 1)
      }
    })
    for (const share of FORKS) {
      const x = Math.round(canvas.width * share) - CORNER
      if (x < canvas.width * grown) dot({ x, y: main }, 0.9, 3)
    }
  }

  new ResizeObserver(() => {
    canvas.width = Math.floor(room.clientWidth / CELL)
    canvas.height = Math.ceil(room.clientHeight / CELL)
    canvas.style.width = `${canvas.width * CELL}px`
    canvas.style.height = `${canvas.height * CELL}px`
    context.fillStyle = color
    lines = canvas.width < MIN_WIDTH ? [] : linesTo(canvas.width)
    if (still) draw(GROW_MS)
  }).observe(room)
  if (!still) whileVisible(room, draw, '-12% 0px')
}

const canvas = document.querySelector<HTMLCanvasElement>('[data-branches]')
if (canvas) start(canvas)
