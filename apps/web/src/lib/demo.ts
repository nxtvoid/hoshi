const EVERY_MS = 3800
/** How much of the demo has to be on screen for it to play. */
const IN_VIEW = 0.4

const demo = document.querySelector<HTMLElement>('[data-demo]')
const steps = document.querySelector<HTMLElement>('[data-steps]')
const buttons = [...document.querySelectorAll<HTMLButtonElement>('[data-step]')]
const status = document.querySelector<HTMLElement>('[data-step-status]')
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

function play() {
  for (const shot of shots) shot.loading = 'eager'
  timer = setInterval(() => {
    if (document.hidden) return
    show(current + 1)
    if (current < shots.length - 1) return
    stop()
    seen.disconnect()
  }, EVERY_MS)
}

buttons.forEach((button, i) => {
  button.addEventListener('click', () => {
    seen.disconnect()
    stop()
    show(i)
    if (status) status.textContent = shots[i].alt
  })
})

const seen = new IntersectionObserver(
  (entries) => {
    stop()
    if (entries[entries.length - 1].intersectionRatio >= IN_VIEW) play()
  },
  { threshold: [IN_VIEW, IN_VIEW + 0.01] }
)

if (demo && !matchMedia('(prefers-reduced-motion: reduce)').matches) {
  seen.observe(demo)
}

export {}
