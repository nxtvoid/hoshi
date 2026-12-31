/** The side of every pixel the page draws, the sky's included. */
export const CELL = 4

export const still = matchMedia('(prefers-reduced-motion: reduce)').matches

export function tokenOf(element: Element, token: string): string {
  return getComputedStyle(element).getPropertyValue(token).trim()
}

/**
 * Calls `draw` on each frame `element` is in view, with the milliseconds it has been.
 * A negative `margin` waits until it is further inside the screen.
 */
export function whileVisible(
  element: Element,
  draw: (elapsed: number) => void,
  margin = '0px'
) {
  let elapsed = 0
  let last = 0
  let request = 0
  const tick = (now: number) => {
    request = requestAnimationFrame(tick)
    elapsed += Math.max(0, Math.min(now - last, 100))
    last = now
    draw(elapsed)
  }
  new IntersectionObserver(
    (entries) => {
      const entry = entries[entries.length - 1]
      cancelAnimationFrame(request)
      last = performance.now()
      if (entry.isIntersecting) request = requestAnimationFrame(tick)
    },
    { rootMargin: margin }
  ).observe(element)
}
