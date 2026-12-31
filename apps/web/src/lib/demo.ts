const EVERY_MS = 3800

const demo = document.querySelector<HTMLElement>('[data-demo]')
const steps = document.querySelector<HTMLElement>('[data-steps]')
const buttons = [...document.querySelectorAll<HTMLButtonElement>('[data-step]')]
const shots = [...document.querySelectorAll<HTMLImageElement>('[data-shot]')]

let current = 0
let timer: ReturnType<typeof setInterval> | undefined

function show(step: number) {
  current = step
  steps?.style.setProperty('--step', String(step))
  buttons.forEach((button, i) => {
    button.setAttribute('aria-pressed', String(i === step))
  })
  shots.forEach((shot, i) => {
    shot.toggleAttribute('data-on', i === step)
    shot.ariaHidden = i === step ? null : 'true'
  })
}

function stop() {
  clearInterval(timer)
  timer = undefined
}

function playOnce() {
  for (const shot of shots) shot.loading = 'eager'
  timer = setInterval(() => {
    show(current + 1)
    if (current === shots.length - 1) stop()
  }, EVERY_MS)
}

buttons.forEach((button, i) => {
  button.addEventListener('click', () => {
    seen.disconnect()
    stop()
    show(i)
  })
})

const seen = new IntersectionObserver(
  (entries) => {
    if (!entries.some((entry) => entry.isIntersecting)) return
    seen.disconnect()
    playOnce()
  },
  { threshold: 0.4 }
)

if (demo && !matchMedia('(prefers-reduced-motion: reduce)').matches) {
  seen.observe(demo)
}

export {}
