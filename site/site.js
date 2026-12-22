// Resolves direct asset URLs from the latest GitHub release. Links fall back to
// the releases page when the API is unavailable or rate limited.
const API = 'https://api.github.com/repos/gregogalante/unison/releases/latest'

const TEXT = {
  en: { others: 'Intel build below', firstLaunch: 'First launch on macOS' },
  it: { others: 'Versione Intel più sotto', firstLaunch: 'Primo avvio su macOS' }
}[document.documentElement.lang]

async function loadRelease () {
  const response = await fetch(API, { headers: { Accept: 'application/vnd.github+json' } })
  if (!response.ok) throw new Error(`GitHub API ${response.status}`)
  return response.json()
}

function applyRelease (release) {
  const urlFor = suffix => release.assets.find(asset => asset.name.endsWith(suffix))?.browser_download_url

  for (const link of document.querySelectorAll('[data-asset]')) {
    const url = urlFor(link.dataset.asset)
    if (url) link.href = url
  }

  const releaseLink = document.getElementById('release-link')
  releaseLink.textContent = release.name || release.tag_name
  releaseLink.href = release.html_url

  // Browsers do not expose Apple Silicon vs Intel reliably; Apple Silicon is the default.
  const url = urlFor('_arm64.dmg')
  if (url) {
    document.getElementById('primary-download').href = url
    document.getElementById('release-note').replaceChildren(
      `${release.tag_name} · Apple Silicon · ${TEXT.others} · `,
      Object.assign(document.createElement('a'), { href: '#macos', textContent: TEXT.firstLaunch })
    )
  }
}

loadRelease().then(applyRelease).catch(error => console.warn('Release lookup failed:', error))
