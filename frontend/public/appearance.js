// Both windows load this before painting, including when the ball opens later.
;(() => {
  const key = 'voxminutes.appearance'
  const root = document.documentElement
  function apply(value) {
    root.dataset.palette = ['coral', 'blue', 'teal', 'iris'].includes(value) ? value : 'garnet'
    window.dispatchEvent(new Event('vox-palette'))
  }
  function read() {
    try {
      apply(localStorage.getItem(key))
    } catch {
      apply(null)
    }
  }
  window.setVoxPalette = (value) => {
    apply(value)
    try {
      localStorage.setItem(key, root.dataset.palette)
      return true
    } catch {
      return false
    }
  }
  window.addEventListener('storage', (e) => {
    if (e.key === key || e.key === null) read()
  })
  read()
})()
