import { fetchLatestRelease, latestReleaseUrl, type Platform } from './release'

/** `other` is a phone, or a system hoshi has no installer for. */
type Visitor = Platform | 'other'

function visitorPlatform(): Visitor {
  const ua = navigator.userAgent
  if (/Windows NT/.test(ua)) return 'windows'
  const isIpad = navigator.maxTouchPoints > 1
  if (/Macintosh/.test(ua)) return isIpad ? 'other' : 'macos'
  return /Linux/.test(ua) && !/Android/.test(ua) ? 'linux' : 'other'
}

function linkVisitor(visitor: Visitor) {
  const installer = document.querySelector<HTMLAnchorElement>(
    `[data-download="${visitor}"]`
  )
  for (const el of document.querySelectorAll<HTMLAnchorElement>(
    '[data-download-visitor]'
  )) {
    el.href = installer?.href ?? latestReleaseUrl
  }
}

function showPlatform(platform: Visitor) {
  for (const el of document.querySelectorAll<HTMLElement>(
    '[data-for-platform]'
  )) {
    el.hidden = el.dataset.forPlatform !== platform
  }
  for (const el of document.querySelectorAll<HTMLElement>(
    '[data-other-platform]'
  )) {
    el.hidden = el.dataset.otherPlatform === platform
  }
  for (const el of document.querySelectorAll<HTMLElement>('[data-also]')) {
    el.hidden = platform === 'other'
  }
  linkVisitor(platform)
}

async function refreshLinks() {
  const release = await fetchLatestRelease()
  if (!release.version) return
  for (const el of document.querySelectorAll<HTMLAnchorElement>(
    '[data-download]'
  )) {
    const platform = el.dataset.download as Platform
    el.href = release.downloads[platform]
  }
  linkVisitor(visitorPlatform())
  for (const el of document.querySelectorAll<HTMLElement>(
    '[data-release-version]'
  )) {
    el.textContent = `v${release.version}`
  }
  for (const el of document.querySelectorAll<HTMLElement>(
    '[data-release-meta]'
  )) {
    el.hidden = false
  }
  for (const el of document.querySelectorAll<HTMLAnchorElement>(
    '[data-release-notes]'
  )) {
    el.href = release.notesUrl
  }
}

showPlatform(visitorPlatform())
refreshLinks()
