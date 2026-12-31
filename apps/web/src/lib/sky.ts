const CELL = 4
const BAYER = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5]
const SHADES = 12
/** The shade night ends on and dawn starts from. */
const DUSK = 4
const DAWN_ROWS = 80
const TWINKLE_MS = 420

type Rgb = [number, number, number]
type Box = { left: number; top: number; right: number; bottom: number }
type Star = { x: number; y: number; seed: number; glow: number }

function readColor(token: string): Rgb {
  const context = new OffscreenCanvas(1, 1).getContext('2d')!
  context.fillStyle = getComputedStyle(document.documentElement)
    .getPropertyValue(token)
    .trim()
  context.fillRect(0, 0, 1, 1)
  const [r, g, b] = context.getImageData(0, 0, 1, 1).data
  return [r, g, b]
}

function randomFrom(seed: number) {
  let state = seed
  return () => {
    state = (state * 16807) % 2147483647
    return state / 2147483647
  }
}

/** Sizes the canvas to cover its parent in whole cells; `null` when nothing changed. */
function fit(canvas: HTMLCanvasElement) {
  const parent = canvas.parentElement!
  const width = Math.ceil(parent.clientWidth / CELL)
  const height = Math.ceil(parent.clientHeight / CELL)
  if (canvas.width === width && canvas.height === height) return null
  canvas.width = width
  canvas.height = height
  canvas.style.width = `${width * CELL}px`
  canvas.style.height = `${height * CELL}px`
  return { width, height, center: parent.clientWidth / CELL / 2 }
}

function paint(
  canvas: HTMLCanvasElement,
  colorAt: (x: number, y: number) => Rgb
) {
  const context = canvas.getContext('2d')!
  const image = context.createImageData(canvas.width, canvas.height)
  for (let y = 0; y < canvas.height; y++) {
    for (let x = 0; x < canvas.width; x++) {
      const [r, g, b] = colorAt(x, y)
      image.data.set([r, g, b, 255], (y * canvas.width + x) * 4)
    }
  }
  context.putImageData(image, 0, 0)
}

/** Blends the shades `from` to `to` over `progress` with ordered dithering. */
function dithered(
  shades: Rgb[],
  from: number,
  to: number,
  progress: number,
  x: number,
  y: number
): Rgb {
  const place = from + Math.min(1, progress) * (to - from)
  const shade = Math.floor(place)
  const threshold = (BAYER[(y % 4) * 4 + (x % 4)] + 0.5) / 16
  return shades[Math.min(to, place - shade > threshold ? shade + 1 : shade)]
}

function textBoxes(canvas: HTMLCanvasElement): Box[] {
  const origin = canvas.getBoundingClientRect()
  return [...document.querySelectorAll('[data-clear]')].flatMap((element) => {
    const range = document.createRange()
    range.selectNodeContents(element)
    return [...range.getClientRects()].map((rect) => ({
      left: (rect.left - origin.left) / CELL - 2,
      top: (rect.top - origin.top) / CELL - 1,
      right: (rect.right - origin.left) / CELL + 2,
      bottom: (rect.bottom - origin.top) / CELL + 1
    }))
  })
}

function scatter(canvas: HTMLCanvasElement): Star[] {
  const random = randomFrom(7)
  const boxes = textBoxes(canvas)
  const count = Math.round((canvas.width * canvas.height) / 480)
  const stars: Star[] = []
  for (let i = 0; i < count; i++) {
    const x = Math.floor(random() * canvas.width)
    const depth = random() ** 1.5
    const y = Math.floor(depth * canvas.height)
    const seed = random()
    const hidden = boxes.some(
      (box) => x > box.left && x < box.right && y > box.top && y < box.bottom
    )
    if (!hidden) stars.push({ x, y, seed, glow: 1 - depth * 0.9 })
  }
  return stars
}

function drawStars(
  canvas: HTMLCanvasElement,
  stars: Star[],
  color: Rgb,
  frame: number
) {
  const context = canvas.getContext('2d')!
  context.clearRect(0, 0, canvas.width, canvas.height)
  context.fillStyle = `rgb(${color.join(' ')})`
  for (const { x, y, seed, glow } of stars) {
    const bright = (Math.floor(seed * 40) + frame) % 9 === 0
    context.globalAlpha = glow * (bright ? 1 : 0.35 + seed * 0.5)
    context.fillRect(x, y, 1, 1)
    if (seed > 0.93) {
      context.globalAlpha *= 0.55
      context.fillRect(x - 1, y, 3, 1)
      context.fillRect(x, y - 1, 1, 3)
    }
  }
}

function startNight(shades: Rgb[], star: Rgb) {
  const sky = document.querySelector<HTMLCanvasElement>('[data-sky="night"]')
  const above = document.querySelector<HTMLCanvasElement>('[data-sky="stars"]')
  if (!sky || !above) return
  let stars: Star[] = []
  let frame = 0
  const draw = () => {
    const size = fit(sky)
    if (!size) return
    fit(above)
    paint(sky, (x, y) => dithered(shades, 0, DUSK, y / size.height, x, y))
    stars = scatter(above)
    drawStars(above, stars, star, frame)
  }
  draw()
  new ResizeObserver(draw).observe(sky.parentElement!)

  if (matchMedia('(prefers-reduced-motion: reduce)').matches) return
  let visible = true
  new IntersectionObserver((entries) => {
    visible = entries[entries.length - 1].isIntersecting
  }).observe(sky.parentElement!)
  setInterval(() => {
    if (visible && !document.hidden) drawStars(above, stars, star, ++frame)
  }, TWINKLE_MS)
}

function startDawn(shades: Rgb[], hill: Rgb, hillEdge: Rgb) {
  const canvas = document.querySelector<HTMLCanvasElement>('[data-sky="dawn"]')
  if (!canvas) return
  const day = SHADES - 1
  const draw = () => {
    const size = fit(canvas)
    if (!size) return
    const { height, center } = size
    const sun = { y: height - 46, radius: 50 }
    paint(canvas, (x, y) => {
      const checker = (x + y) % 2 === 0
      const u = x - center
      const near =
        height -
        20 -
        Math.round(5 * Math.sin(u / 47 + 6) + 2 * Math.sin(u / 9 + 3))
      if (y > near) return y - near < 4 && checker ? shades[6] : shades[0]
      const far =
        height -
        34 -
        Math.round(12 * Math.sin(u / 34 + 5) + 5 * Math.sin(u / 11 + 0.6))
      if (y > far) return y - far < 5 && checker ? hillEdge : hill
      if (Math.hypot(u, y - sun.y) < sun.radius) {
        return y > sun.y - 14 && checker ? shades[5] : shades[0]
      }
      return dithered(shades, DUSK, day, y / DAWN_ROWS, x, y)
    })
  }
  draw()
  new ResizeObserver(draw).observe(canvas.parentElement!)
}

document.fonts.ready.then(() => {
  const shades = Array.from({ length: SHADES }, (_, i) =>
    readColor(`--sky-${i}`)
  )
  startNight(shades, readColor('--star'))
  startDawn(shades, readColor('--hill'), readColor('--hill-edge'))
})
