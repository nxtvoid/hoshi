const EVERY_MS = 4200
const RESIZE: KeyframeAnimationOptions = {
  duration: 900,
  easing: 'cubic-bezier(0.22, 1, 0.36, 1)'
}

const chip = document.querySelector<HTMLElement>('[data-chip]')
const names = [...document.querySelectorAll<HTMLElement>('[data-name]')]

let current = 0

function showNext(chip: HTMLElement) {
  const from = getComputedStyle(chip).width
  const previous = current
  current = (current + 1) % names.length
  names.forEach((name, i) => {
    name.toggleAttribute('data-on', i === current)
    name.toggleAttribute('data-leaving', i === previous)
  })
  chip.animate(
    [{ width: from }, { width: getComputedStyle(chip).width }],
    RESIZE
  )
}

if (chip && !matchMedia('(prefers-reduced-motion: reduce)').matches) {
  let visible = true
  new IntersectionObserver((entries) => {
    visible = entries[entries.length - 1].isIntersecting
  }).observe(chip)
  setInterval(() => {
    if (visible && !document.hidden) showNext(chip)
  }, EVERY_MS)
}

export {}
