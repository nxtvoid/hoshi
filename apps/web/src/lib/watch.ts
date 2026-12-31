import { CELL, still, tokenOf, whileVisible } from './pixels'

/** When each check finishes, when the star wakes and when it all starts again. */
const FINISHED_MS = [1500, 2700, 3500, 4900]
const AWAKE_MS = 5300
const LOOP_MS = 13000

const SIZE = 7
const GAP = 3
const HEIGHT = 30
/** Around a check, clockwise. */
const RING = [
  ...[1, 2, 3, 4, 5].map((x) => [x, 0]),
  ...[1, 2, 3, 4, 5].map((y) => [6, y]),
  ...[5, 4, 3, 2, 1].map((x) => [x, 6]),
  ...[5, 4, 3, 2, 1].map((y) => [0, y])
]
const TICK = [
  [1, 3],
  [2, 4],
  [3, 3],
  [4, 2],
  [5, 1]
]
const Z = [
  ...[0, 1, 2, 3].map((x) => [x, 0]),
  [2, 1],
  [1, 2],
  ...[0, 1, 2, 3].map((x) => [x, 3])
]
const Z_MS = 2400

function start(scene: HTMLElement, canvas: HTMLCanvasElement) {
  const room = canvas.parentElement!
  const context = canvas.getContext('2d')!
  const star = tokenOf(canvas, '--star')
  const face = tokenOf(canvas, '--star-face')

  const dot = (x: number, y: number, alpha: number, color = star) => {
    context.globalAlpha = alpha
    context.fillStyle = color
    context.fillRect(x, y, 1, 1)
  }

  const drawCheck = (index: number, now: number) => {
    const left = 3 + index * (SIZE + GAP)
    const top = HEIGHT - SIZE - 3
    if (now >= FINISHED_MS[index]) {
      const landed = now - FINISHED_MS[index] < 160 ? 1 : 0
      context.globalAlpha = 1
      context.fillStyle = star
      context.fillRect(left + 1, top - landed, SIZE - 2, SIZE)
      context.fillRect(left, top + 1 - landed, SIZE, SIZE - 2)
      for (const [x, y] of TICK) dot(left + x, top + y + 1 - landed, 1, face)
      return
    }
    const lit = Math.floor(now / 70) + index * 5
    RING.forEach(([x, y], i) => {
      const behind = (lit - i + RING.length * 1000) % RING.length
      dot(left + x, top + y, behind < 6 ? 0.9 - behind * 0.12 : 0.22)
    })
  }

  const drawSleep = (now: number) => {
    const right = canvas.width - 9
    for (const offset of [0, Z_MS / 2]) {
      const life = ((now + offset) % Z_MS) / Z_MS
      const x = right + Math.round(Math.sin(life * 5) * 2)
      const y = 14 - Math.floor(life * 13)
      const alpha = Math.sin(life * Math.PI) * 0.9
      for (const [zx, zy] of Z) dot(x + zx, y + zy, alpha)
    }
  }

  let shown = still ? AWAKE_MS : 0
  const draw = (now: number) => {
    shown = now
    context.clearRect(0, 0, canvas.width, canvas.height)
    FINISHED_MS.forEach((_, i) => {
      drawCheck(i, now)
    })
    const awake = now >= AWAKE_MS
    scene.toggleAttribute('data-awake', awake)
    if (!awake) drawSleep(now)
  }

  new ResizeObserver(() => {
    canvas.width = Math.floor(room.clientWidth / CELL)
    canvas.height = HEIGHT
    canvas.style.width = `${canvas.width * CELL}px`
    canvas.style.height = `${HEIGHT * CELL}px`
    draw(shown)
  }).observe(room)
  if (!still)
    whileVisible(scene, (elapsed) => draw(elapsed % LOOP_MS), '-12% 0px')
}

const scene = document.querySelector<HTMLElement>('[data-watch]')
const canvas = document.querySelector<HTMLCanvasElement>('[data-checks]')
if (scene && canvas) start(scene, canvas)
