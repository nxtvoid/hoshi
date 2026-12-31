import { CELL, still, tokenOf, whileVisible } from './pixels'

/** How far the canvas reaches past the window on each side, in cells. */
const MARGIN = 5
/** How far from the window the comet flies, in cells. */
const DISTANCE = 2
const CORNER = 5
const TAIL = 34
const CELLS_PER_SECOND = 50

type Cell = { x: number; y: number }

/** The cells around the window, clockwise from its top left corner. */
function orbit(columns: number, rows: number): Cell[] {
  const start = MARGIN - DISTANCE
  const right = columns - 1 - start
  const bottom = rows - 1 - start
  const cells: Cell[] = []
  const add = (x: number, y: number) => {
    const cell = { x: Math.round(x), y: Math.round(y) }
    const last = cells.at(-1)
    if (last?.x !== cell.x || last.y !== cell.y) cells.push(cell)
  }
  const turn = (x: number, y: number, from: number) => {
    for (let step = 0; step <= 12; step++) {
      const angle = from + (step / 12) * (Math.PI / 2)
      add(x + CORNER * Math.cos(angle), y + CORNER * Math.sin(angle))
    }
  }
  for (let x = start + CORNER; x <= right - CORNER; x++) add(x, start)
  turn(right - CORNER, start + CORNER, -Math.PI / 2)
  for (let y = start + CORNER; y <= bottom - CORNER; y++) add(right, y)
  turn(right - CORNER, bottom - CORNER, 0)
  for (let x = right - CORNER; x >= start + CORNER; x--) add(x, bottom)
  turn(start + CORNER, bottom - CORNER, Math.PI / 2)
  for (let y = bottom - CORNER; y >= start + CORNER; y--) add(start, y)
  turn(start + CORNER, start + CORNER, Math.PI)
  return cells
}

function draw(context: CanvasRenderingContext2D, path: Cell[], head: number) {
  context.clearRect(0, 0, context.canvas.width, context.canvas.height)
  for (let i = TAIL; i >= 0; i--) {
    const { x, y } = path[(head - i + path.length) % path.length]
    const fade = 1 - i / (TAIL + 1)
    if (fade < 0.6 && (x + y) % 2 === 0) continue
    context.globalAlpha = fade ** 2 * 0.85
    context.fillRect(x, y, 1, 1)
  }
  const { x, y } = path[head]
  context.globalAlpha = 0.4
  context.fillRect(x - 1, y, 3, 1)
  context.fillRect(x, y - 1, 1, 3)
  context.globalAlpha = 1
  context.fillRect(x, y, 1, 1)
}

function start(canvas: HTMLCanvasElement) {
  const around = canvas.parentElement!
  const context = canvas.getContext('2d')!
  const color = tokenOf(canvas, '--star')
  let path: Cell[] = []
  let drawn = -1

  new ResizeObserver(() => {
    canvas.width = Math.round(around.clientWidth / CELL) + 2 * MARGIN
    canvas.height = Math.round(around.clientHeight / CELL) + 2 * MARGIN
    canvas.style.width = `${canvas.width * CELL}px`
    canvas.style.height = `${canvas.height * CELL}px`
    context.fillStyle = color
    path = orbit(canvas.width, canvas.height)
    drawn = -1
  }).observe(around)

  whileVisible(around, (elapsed) => {
    if (path.length === 0) return
    const head = Math.floor((elapsed / 1000) * CELLS_PER_SECOND) % path.length
    if (head === drawn) return
    drawn = head
    draw(context, path, head)
  })
}

const canvas = document.querySelector<HTMLCanvasElement>('[data-comet]')
if (canvas && !still) start(canvas)
