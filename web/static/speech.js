(() => {
  const card = document.querySelector('#speechDemo')
  if (!card) return

  const flow = card.querySelector('#pipelineFlow')
  const pill = card.querySelector('#pipelinePill')
  const dots = [...card.querySelectorAll('#pipelineDots span')]
  const wash = card.querySelector('#pipelineWash')
  const blobs = [...wash.children]
  const pillLang = card.querySelector('#pipelinePillLang')
  const pillLabel = card.querySelector('#pipelinePillLabel')

  const routerNode = card.querySelector('#pipelineRouter')
  const dotRouter = card.querySelector('#pipelineDotRouter')
  const routerCode = card.querySelector('#pipelineRouterCode')
  const outputText = card.querySelector('#pipelineOutputText')

  const langButtons = [...card.querySelectorAll('.lang-toggle')]

  const tracks = {
    en: {
      row: card.querySelector('#pipelineRowEn'),
      ram: card.querySelector('#pipelineRamEn'),
      fill: card.querySelector('#pipelineFillEn'),
      asr: card.querySelector('#pipelineEnAsr'),
      pol: card.querySelector('#pipelineEnPol'),
      dotAsr: card.querySelector('#pipelineDotEnAsr'),
      dotPol: card.querySelector('#pipelineDotEnPol'),
      split: card.querySelector('#pipelineSplitEn')
    },
    hr: {
      row: card.querySelector('#pipelineRowHr'),
      ram: card.querySelector('#pipelineRamHr'),
      fill: card.querySelector('#pipelineFillHr'),
      asr: card.querySelector('#pipelineHrAsr'),
      pol: card.querySelector('#pipelineHrPol'),
      dotAsr: card.querySelector('#pipelineDotHrAsr'),
      dotPol: card.querySelector('#pipelineDotHrPol'),
      split: card.querySelector('#pipelineSplitHr')
    }
  }

  const takes = {
    en: {
      code: 'EN',
      tokens: [
        { text: 'uh', filler: true },
        { text: 'send' },
        { text: 'the' },
        { text: 'invoice,' },
        { text: 'no wait,', filler: true },
        { text: 'send' },
        { text: 'it' },
        { text: 'tomorrow' },
        { text: 'morning' }
      ],
      bursts: [3, 5, 7, 9],
      polished: 'Send the invoice tomorrow morning.',
      totalMb: 879,
      ramRatio: 0.62
    },
    hr: {
      code: 'HR',
      tokens: [
        { text: 'ovaj', filler: true },
        { text: 'pošalji' },
        { text: 'mi' },
        { text: 'novi' },
        { text: 'build,' },
        { text: 'mislim', filler: true },
        { text: 'nakon' },
        { text: 'ručka' }
      ],
      bursts: [3, 5, 8],
      polished: 'Pošalji mi novi build nakon ručka.',
      totalMb: 1424,
      ramRatio: 0.96
    }
  }

  const reducedMotion = matchMedia('(prefers-reduced-motion: reduce)')
  const styles = getComputedStyle(document.documentElement)
  const tokenColor = name => styles.getPropertyValue(name).trim()
  const hexRgb = hex => hex.slice(1).match(/../g).map(value => parseInt(value, 16))
  const phaseColors = [
    hexRgb(tokenColor('--signal-red') || '#ff3b4d'),
    hexRgb('#ffffff'),
    hexRgb(tokenColor('--signal-magenta') || '#ce5cff')
  ]
  const clamp = value => Math.max(0, Math.min(1, value))

  let currentLang = 'hr'
  let isVisible = false
  let frame = 0
  let cycleTimer = 0
  let swapTimer = 0
  let started = 0
  let lastTick = 0
  let levels = Array(15).fill(0)
  let glowLevels = [0, 0, 0]
  let liveColor = [...phaseColors[0]]

  let outputStage = ''
  let rawSpan = null
  let caretSpan = null
  let renderedWords = 0

  function setDot(el, color) {
    if (!el) return
    if (!color) el.removeAttribute('data-signal')
    else el.dataset.signal = color
  }

  function syncButtons(lang) {
    langButtons.forEach(button => {
      const active = button.dataset.lang === lang
      button.setAttribute('aria-pressed', String(active))
    })
  }

  // The phase targets and 33 ms ballistics follow crates/diktafon/src/pill.rs.
  function twinkle(col, row, time) {
    const step = time * 2.5
    const beat = Math.floor(step)
    const fraction = step - beat
    const random = key => {
      const value = Math.sin((col * 7.3 + row * 13.7) * 127.1 + key * 311.7) * 43758.547
      return value - Math.floor(value)
    }
    const a = random(beat) > 0.7 ? 1 : 0
    const b = random(beat + 1) > 0.7 ? 1 : 0
    const ease = fraction < 0.5 ? fraction * 2 : (1 - fraction) * 2
    return Math.max(a * (1 - fraction), b * fraction) * (0.55 + 0.45 * ease)
  }

  function voiceBand(col, time) {
    const phrase = 0.35 + 0.65 * Math.abs(Math.sin(time * 2.4))
    const spectrum = [0.82, 0.66, 0.52, 0.4, 0.3][col % 5]
    return clamp(phrase * spectrum + Math.sin(time * 8.2 + col * 1.6) * 0.16)
  }

  function dotTarget(col, row, time) {
    if (time < 2.7) return clamp(voiceBand(col, time) * 3.6 - (2 - row))
    if (time < 4.05) {
      const scan = (time * 4.4) % 7 - 1
      return Math.max(0, 1 - Math.abs(col - scan) / 1.5) * 0.92
    }
    if (time < 5.45) return twinkle(col, row, time)
    return clamp(Math.min(1, (time - 5.45) / 0.38) * 4.4 - (2 - row))
  }

  function resetTrack(track) {
    track.row.classList.remove('is-loaded', 'is-unloaded')
    track.asr.classList.remove('is-running')
    track.pol.classList.remove('is-running')
    setDot(track.dotAsr, null)
    setDot(track.dotPol, null)
    track.split.removeAttribute('data-phase')
    track.split.classList.remove('is-dim')
  }

  function initStreamOutput() {
    clearTimeout(swapTimer)
    outputStage = 'stream'
    renderedWords = 0
    outputText.classList.remove('is-complete', 'is-swapping')
    outputText.textContent = ''
    rawSpan = document.createElement('span')
    rawSpan.className = 'pipeline-raw'
    caretSpan = document.createElement('span')
    caretSpan.className = 'speech-caret'
    caretSpan.setAttribute('aria-hidden', 'true')
    outputText.append(rawSpan, caretSpan)
  }

  function appendWordsUpTo(tokens, count) {
    if (!rawSpan) return
    while (renderedWords < count && renderedWords < tokens.length) {
      const token = tokens[renderedWords]
      if (renderedWords > 0) {
        rawSpan.append(document.createTextNode(' '))
      }
      const word = document.createElement('span')
      word.className = token.filler ? 'speech-word speech-filler' : 'speech-word'
      word.textContent = token.text
      rawSpan.append(word)
      renderedWords += 1
    }
  }

  function finishOutput(polished) {
    if (outputStage === 'complete') return
    outputStage = 'complete'
    clearTimeout(swapTimer)
    const apply = () => {
      outputText.textContent = polished
      outputText.classList.add('is-complete')
      outputText.classList.remove('is-swapping')
    }
    if (reducedMotion.matches) {
      apply()
      return
    }
    outputText.classList.add('is-swapping')
    swapTimer = setTimeout(apply, 95)
  }

  function renderFrame(lang, time) {
    const otherLang = lang === 'en' ? 'hr' : 'en'
    const take = takes[lang]
    const active = tracks[lang]
    const idle = tracks[otherLang]

    const recording = time < 2.7
    const locked = time >= 1.05
    const transcribing = time >= 2.7 && time < 4.05
    const polishing = time >= 4.05 && time < 5.45
    const blooming = time >= 5.45

    pill.dataset.phase = recording ? 'recording' : transcribing ? 'transcribing' : 'polishing'
    if (recording && locked) {
      pill.dataset.langLocked = 'true'
    } else {
      delete pill.dataset.langLocked
    }

    resetTrack(active)
    resetTrack(idle)
    routerNode.classList.toggle('is-active', recording && locked)
    setDot(dotRouter, recording && locked ? 'red' : null)
    flow.classList.toggle('is-receded', blooming)

    if (!locked) {
      routerCode.textContent = 'Auto'
      active.ram.textContent = 'Standby'
      idle.ram.textContent = 'Standby'
      active.fill.style.transform = 'scaleX(0)'
      idle.fill.style.transform = 'scaleX(0)'
      pillLabel.textContent = `0:0${Math.floor(time)}`
    } else {
      routerCode.textContent = take.code
      active.row.classList.add('is-loaded')
      active.ram.textContent = `${take.totalMb.toLocaleString('en-US')} MB loaded`
      active.fill.style.transform = `scaleX(${take.ramRatio})`

      idle.row.classList.add('is-unloaded')
      idle.ram.textContent = 'Unloaded · 0 MB'
      idle.fill.style.transform = 'scaleX(0)'
      idle.split.classList.add('is-dim')

      if (recording) {
        active.split.dataset.phase = 'red'
        pillLabel.textContent = `0:0${Math.floor(time)}`
      } else if (transcribing) {
        active.split.dataset.phase = 'white'
        active.asr.classList.add('is-running')
        setDot(active.dotAsr, 'white')
        pillLabel.textContent = 'Transcribing'
      } else if (polishing) {
        active.split.dataset.phase = 'magenta'
        active.pol.classList.add('is-running')
        setDot(active.dotPol, 'magenta')
        pillLabel.textContent = 'Polishing'
      } else {
        active.split.dataset.phase = 'white'
        setDot(active.dotPol, 'white')
        pillLabel.textContent = 'Pasted'
      }
    }

    if (recording) {
      if (outputStage !== 'stream') initStreamOutput()
      const streamStart = 0.3
      const streamSpan = 2.1
      if (time >= streamStart) {
        const step = streamSpan / take.bursts.length
        const burstIndex = Math.min(
          take.bursts.length - 1,
          Math.floor((time - streamStart) / step)
        )
        appendWordsUpTo(take.tokens, take.bursts[burstIndex])
      }
    } else if (transcribing) {
      if (outputStage !== 'stream') initStreamOutput()
      appendWordsUpTo(take.tokens, take.tokens.length)
      if (caretSpan && caretSpan.isConnected) caretSpan.remove()
    } else if (polishing) {
      if (outputStage !== 'stream') initStreamOutput()
      appendWordsUpTo(take.tokens, take.tokens.length)
      if (caretSpan && caretSpan.isConnected) caretSpan.remove()
      if (rawSpan) rawSpan.classList.add('is-striking')
    } else {
      finishOutput(take.polished)
    }

    const targetColor = recording
      ? phaseColors[0]
      : (transcribing || blooming)
        ? phaseColors[1]
        : phaseColors[2]
    liveColor = liveColor.map((value, i) => value + (targetColor[i] - value) * 0.24)
    const channels = liveColor.map(Math.round).join(' ')

    dots.forEach((dot, i) => {
      const target = dotTarget(i % 5, Math.floor(i / 5), time)
      levels[i] += (target - levels[i]) * (target > levels[i] ? 0.55 : 0.14)
      const lit = levels[i]
      dot.style.backgroundColor = `rgb(${channels} / ${0.24 + lit * 0.76})`
      dot.style.opacity = '1'
      dot.style.boxShadow = lit > 0.3
        ? `0 0 ${4 + lit * 6}px rgb(${channels} / ${lit * 242 / 255})`
        : 'none'
    })

    wash.style.opacity = recording ? '0.4' : '0'
    blobs.forEach((blob, i) => {
      const target = voiceBand(i * 2, time)
      glowLevels[i] += (target - glowLevels[i]) * (target > glowLevels[i] ? 0.55 : 0.08)
      blob.style.left = `${[30, 85, 140][i] + Math.sin(time * 0.4 + i * 2.1) * 16 - 4}px`
      blob.style.opacity = `${Math.min(1, 0.22 + glowLevels[i]) * 170 / 255}`
    })
  }

  function renderStatic(lang) {
    stop()
    currentLang = lang
    syncButtons(lang)
    const take = takes[lang]
    pillLang.textContent = take.code
    outputStage = ''
    renderFrame(lang, 6.0)
    pill.dataset.phase = 'recording'
    pill.dataset.langLocked = 'true'
    pillLabel.textContent = 'Pasted'
    wash.style.opacity = '0'
    dots.forEach(dot => {
      dot.style.backgroundColor = 'rgb(255 255 255 / 0.85)'
      dot.style.opacity = '1'
      dot.style.boxShadow = 'none'
    })
  }

  function stop() {
    cancelAnimationFrame(frame)
    clearTimeout(cycleTimer)
    clearTimeout(swapTimer)
    frame = 0
  }

  function play(lang) {
    stop()
    currentLang = lang
    syncButtons(lang)

    if (reducedMotion.matches) {
      renderStatic(lang)
      return
    }
    if (document.hidden || !isVisible) return

    const take = takes[lang]
    pillLang.textContent = take.code
    outputStage = ''
    levels = Array(15).fill(0)
    glowLevels = [0, 0, 0]
    liveColor = [...phaseColors[0]]
    started = performance.now()
    lastTick = started
    delete pill.dataset.langLocked
    renderFrame(lang, 0)

    function tick(now) {
      const elapsed = now - started
      if (elapsed >= 7600) {
        frame = 0
        if (isVisible && !document.hidden && !reducedMotion.matches) {
          cycleTimer = setTimeout(() => {
            play(lang === 'hr' ? 'en' : 'hr')
          }, 500)
        }
        return
      }
      if (now - lastTick >= 33) {
        renderFrame(lang, elapsed / 1000)
        lastTick = now
      }
      frame = requestAnimationFrame(tick)
    }

    frame = requestAnimationFrame(tick)
  }

  langButtons.forEach(button => {
    button.addEventListener('click', () => {
      const lang = button.dataset.lang
      if (!takes[lang]) return
      if (reducedMotion.matches) {
        renderStatic(lang)
      } else {
        isVisible = true
        play(lang)
      }
    })
  })

  reducedMotion.addEventListener('change', () => {
    if (reducedMotion.matches) {
      renderStatic(currentLang)
    } else if (isVisible && !document.hidden) {
      play(currentLang)
    }
  })

  document.addEventListener('visibilitychange', () => {
    if (document.hidden) {
      stop()
    } else if (isVisible && !reducedMotion.matches) {
      play(currentLang)
    }
  })

  const observer = new IntersectionObserver(entries => {
    const visible = entries[0].isIntersecting
    isVisible = visible
    if (visible) {
      if (reducedMotion.matches) renderStatic(currentLang)
      else play(currentLang)
    } else {
      stop()
    }
  }, { threshold: 0.25 })

  observer.observe(card)
})()
