const $ = (id) => document.getElementById(id)
const bundle = JSON.parse($('bundle').textContent)
const { pairs, market, groups } = bundle
const pct = (r, places = 2) =>
  r == null ? 'Unknown' : (r < 0 ? '−' : r > 0 ? '+' : '') + Math.abs(r * 100).toFixed(places) + '%'
const number = (n, d = 0) =>
  Math.abs(n).toLocaleString('en-GB', { minimumFractionDigits: d, maximumFractionDigits: d })
const gbp = (n, d = 0) => (n === null ? 'Unknown' : (n < 0 ? '−' : '') + '£' + number(n, d))
const tone = (v) => (v === null ? '' : v < 0 ? 'negative' : v > 0 ? 'positive' : '')
const color = (v, label = pct(v)) => '<span class="' + tone(v) + '">' + label + '</span>'
const nice = (k) =>
  ({ original: 'Original', core: 'Core', extended: 'Extended', broad: 'Broad', custom: 'My list' })[k]
const ymd = (at) => new Date(at * 1000).toISOString().slice(0, 10)
const dateTag = (at) =>
  new Date(at * 1000).toLocaleDateString('en-GB', {
    timeZone: 'UTC',
    day: 'numeric',
    month: 'short',
    year: 'numeric',
  })
const formatDip = (x) => (x === null ? 'Unknown' : (x * 100).toFixed(2) + '%')
const controls = Object.keys(groups)
const allowed = (k) => groups[k].filter((x) => pairs.includes(x))
let chosen = 'core',
  picked = new Set(allowed(chosen)),
  computed,
  base
$('budget').textContent =
  'The research account starts with ' +
  gbp(bundle.policy.initial_cash_gbp) +
  ' and can fund ' +
  bundle.policy.capacity +
  ' positions with ' +
  gbp(bundle.policy.ticket_gbp) +
  ' entries.'
$('corr').textContent = 'The correlation check uses ' + bundle.policy.return_periods + ' aligned returns.'
$('part').textContent = (100 * bundle.policy.hourly_participation).toFixed(0) + '%'
function setGroup(k) {
  chosen = k
  picked = new Set(allowed(k))
  document.querySelectorAll('#coins input').forEach((e) => {
    e.checked = picked.has(e.value)
  })
  update()
}
function plot(idx) {
  if (!computed) return
  const svg = $('plot'),
    W = svg.getBoundingClientRect().width,
    H = svg.getBoundingClientRect().height
  if (W < 10) return
  svg.setAttribute('viewBox', '0 0 ' + W + ' ' + H)
  const s = computed.levels,
    b = base.levels,
    len = s.length,
    g = [...s, ...b].map((p) => p[1]).filter((x) => x !== null)
  const low = Math.min(...g),
    high = Math.max(...g),
    extra = Math.max(6, (high - low) * 0.1)
  const min = low - extra,
    max = high + extra,
    gutter = 56,
    span = W - gutter - 7
  const x = (i) => gutter + (span * i) / (len - 1),
    y = (v) => 8 + (H - 39) * (1 - (v - min) / (max - min))
  let body = ''
  for (let j = 0; j < 5; j++) {
    const value = min + ((max - min) * j) / 4
    body += '<path d="M' + gutter + ' ' + y(value) + 'H' + (W - 7) + '" stroke="#dfe8e8"/>'
    body += '<text x="0" y="' + (y(value) + 4) + '" fill="#516979" font-size="11">' + gbp(value) + '</text>'
  }
  const steps = W > 560 ? 5 : 2
  for (let j = 0; j <= steps; j++) {
    const i = Math.round(((len - 1) * j) / steps)
    const time = new Date(s[i][0] * 1000).toLocaleDateString('en-GB', {
      month: 'short',
      year: '2-digit',
      timeZone: 'UTC',
    })
    body +=
      '<text x="' +
      x(i) +
      '" y="' +
      (H - 5) +
      '" fill="#516979" font-size="11" text-anchor="' +
      (j === 0 ? 'start' : j === steps ? 'end' : 'middle') +
      '">' +
      time +
      '</text>'
  }
  body +=
    '<path d="M' +
    gutter +
    ' ' +
    y(bundle.policy.initial_cash_gbp) +
    'H' +
    (W - 7) +
    '" stroke="#83949c" stroke-dasharray="3 5"/>'
  for (const [vals, ink, weight] of [
    [b, '#476696', 1.7],
    [s, '#006d64', 2.3],
  ]) {
    let d = '',
      pen = 'M'
    vals.forEach(([t, v], i) => {
      if (v === null) {
        pen = 'M'
        return
      }
      d += pen + x(i).toFixed(1) + ' ' + y(v).toFixed(2)
      pen = 'L'
    })
    body +=
      '<path d="' +
      d +
      '" stroke="' +
      ink +
      '" fill="none" stroke-width="' +
      weight +
      '" stroke-linejoin="round"/>'
  }
  body += '<path d="M' + x(idx) + ' 4V' + (H - 25) + '" stroke="#b4bcbc"/>'
  for (const [vals, ink] of [
    [b, '#476696'],
    [s, '#006d64'],
  ])
    if (vals[idx][1] !== null) {
      body +=
        '<circle cx="' +
        x(idx) +
        '" cy="' +
        y(vals[idx][1]) +
        '" r="4" fill="' +
        ink +
        '" stroke="white" stroke-width="1.5"/>'
    }
  svg.innerHTML = body
  $('position').textContent = dateTag(s[idx][0]) + ' · ' + gbp(s[idx][1]) + ' / ' + gbp(b[idx][1])
}
function weekly(r) {
  $('key').innerHTML = [
    ['up', 'green', r.green],
    ['flat', 'flat', r.flat],
    ['down', 'red', r.red],
    ['missing', 'unscored', r.unscored],
  ]
    .map(([key, text, n]) => '<span><i class="' + key + '"></i>' + n + ' ' + text + '</span>')
    .join('')
  $('weekhover').textContent = r.weeks + ' full weeks'
  $('calendar').innerHTML = Object.entries(r.returns)
    .map(([key, v]) => {
      const tip = key + ' · ' + (v === null ? 'missing mark' : pct(v))
      return (
        '<span class="' +
        (v === null ? 'missing' : v === 0 ? 'flat' : v > 0 ? 'up' : 'down') +
        '" title="' +
        tip +
        '"></span>'
      )
    })
    .join('')
}
function activity(r) {
  const rows = r.fills,
    counts = {}
  for (const t of rows) {
    const e = (counts[t.symbol] ??= { buy: 0, sell: 0, fee: 0 })
    e[t.side]++
    e.fee += t.fee_gbp
  }
  $('ledger').textContent = rows.length + ' simulated fills · ' + gbp(r.fees_gbp, 2) + ' paid fees'
  const order = Object.keys(counts).sort((a, b) => r.earn[b] - r.earn[a])
  $('contrib').innerHTML =
    order
      .map(
        (s) =>
          '<tr><td>' +
          s +
          '</td><td>' +
          counts[s].buy +
          '</td><td>' +
          counts[s].sell +
          '</td><td>' +
          gbp(counts[s].fee, 2) +
          '</td><td>' +
          color(r.earn[s], gbp(r.earn[s], 2)) +
          '</td></tr>',
      )
      .join('') || '<tr><td colspan="5">No positions opened.</td></tr>'
  const ranked = rows
    .filter((t) => t.side === 'sell')
    .map((t) => [t, t.price * t.units - t.fee_gbp - bundle.policy.ticket_gbp])
    .sort((a, b) => b[1] - a[1])
  const best = ranked[0]
  let note = 'The portfolio stayed in cash throughout the period.'
  if (rows.length) note = 'The period ended with ' + (r.held.join(', ') || 'no open positions') + '.'
  if (best && best[1] > 0) {
    const tx = best[0],
      i = rows.indexOf(tx),
      entry = rows
        .slice(0, i)
        .reverse()
        .find((t) => t.symbol === tx.symbol)
    note =
      'The largest closed gain was ' +
      gbp(best[1], 2) +
      ' on ' +
      tx.symbol +
      ' from ' +
      dateTag(entry.at) +
      ' to ' +
      dateTag(tx.at) +
      '. Its entry used ' +
      formatDip(entry.share_of_hour) +
      ' of that hour’s printed volume.'
  } else if (best) {
    note = 'No closed position made money after modeled charges.'
  }
  $('diagnosis').textContent = note
  const blocked = (r.blocks.correlation || 0) + (r.blocks['unknown correlation'] || 0)
  $('flags').textContent =
    blocked +
    ' entries blocked by correlation or missing risk data. ' +
    (r.unfilled['missing price'] || 0) +
    ' orders lacked a price. ' +
    r.rejected +
    ' failed the volume check. Estimated sale charges on open positions are included in net contributions.'
  $('transactions').innerHTML = rows
    .slice()
    .reverse()
    .map(
      (t) =>
        '<tr><td>' +
        ymd(t.at) +
        '</td><td>' +
        t.symbol +
        '</td><td>' +
        t.side +
        '</td><td>' +
        number(t.price, t.price < 0.01 ? 8 : t.price < 2 ? 5 : 2) +
        '</td><td>' +
        gbp(t.fee_gbp, 2) +
        '</td><td class="' +
        (t.share_of_hour > bundle.policy.hourly_participation ? 'negative' : '') +
        '">' +
        formatDip(t.share_of_hour) +
        '</td></tr>',
    )
    .join('')
}
function update() {
  const choice = [...picked],
    recent = $('period').value === 'new',
    scenario = $('scenario').value,
    proxy = $('valuation').value === 'coarse'
  document
    .querySelectorAll('#scope button')
    .forEach((b) => b.setAttribute('aria-pressed', String(b.dataset.k === chosen)))
  $('poolnote').textContent =
    chosen === 'custom'
      ? 'Manual list · ' + choice.length + ' selected'
      : groups[chosen]?.includes('AVAX/GBP')
        ? choice.length + ' usable pairs · AVAX unavailable'
        : choice.map((v) => v.split('/')[0]).join(' · ')
  $('count').textContent = choice.length + ' of ' + pairs.length
  $('empty').hidden = !!choice.length
  document.querySelectorAll('.computed').forEach((n) => (n.hidden = !choice.length))
  const selection = chosen === 'custom' ? '--pairs ' + choice.join(',') : '--auto --scope ' + chosen
  $('cmd').textContent = choice.length
    ? 'python3 -m research.market_lab backtest "$work/history" ' +
      selection +
      ' --output "$work/selection.json"'
    : 'Choose a pair first'
  if (bundle.sample) {
    const { start, hours, rounds } = bundle.sample
    $('paper-cmd').textContent = choice.length
      ? 'python3 -m research.market_lab paper "$work/tape" --start ' +
        new Date(start * 1000).toISOString().replace('.000Z', 'Z') +
        ' --hours ' +
        hours +
        (rounds < hours ? ' --partial ' : ' ') +
        selection +
        ' --output "$work/paper-selection.json"'
      : 'Choose a pair first'
    showScreen()
  }
  if (!choice.length) {
    computed = null
    return
  }
  const sets = Object.fromEntries(controls.map((k) => [k, allowed(k)]))
  if (chosen === 'custom') sets.custom = choice
  const cases = Object.fromEntries(
    Object.keys(sets).map((k) => [k, simulate(bundle, sets[k], recent, scenario, proxy)]),
  )
  const r = cases[chosen]
  computed = r
  base = cases.original
  $('heading').textContent = nice(chosen) + (chosen === 'custom' ? '' : ' group')
  $('current').textContent = nice(chosen)
  const margin = r.total === null || base.total === null ? null : r.total - base.total
  const boxes = [
    [
      'Total change',
      pct(r.total),
      margin === null ? 'No comparison' : (margin * 100).toFixed(2) + ' pp vs original',
      tone(r.total),
    ],
    [
      'Green weeks',
      r.green + ' / ' + r.weeks,
      r.unscored ? r.unscored + ' unscored' : r.flat + ' flat · ' + r.red + ' red',
      '',
    ],
    ['Weekly downside', formatDip(r.downside_rms), r.unscored ? 'Missing marks' : 'Root mean square', ''],
    ['Max drawdown', pct(r.drawdown), r.gaps ? r.gaps + ' daily gaps' : 'Daily liquidation value', ''],
  ]
  $('metrics').innerHTML = boxes
    .map(
      ([title, value, note, cl]) =>
        '<div><span class="label">' +
        title +
        '</span><b class="' +
        cl +
        '">' +
        value +
        '</b><small>' +
        note +
        '</small></div>',
    )
    .join('')
  const warnings = []
  if (proxy) warnings.push('This sensitivity permits older daily prices.')
  if (scenario === 'raw') warnings.push('Correlation screening is disabled in this sensitivity.')
  if (r.exceeded_hour_volume)
    warnings.push(r.exceeded_hour_volume + ' fills exceeded the entire printed volume for their hour.')
  if (r.gaps)
    warnings.push(
      r.gaps +
        ' missing daily ' +
        (r.gaps === 1 ? 'mark prevents' : 'marks prevent') +
        ' a complete risk comparison.',
    )
  if (!warnings.length) {
    if (
      recent &&
      chosen === 'core' &&
      scenario === '1' &&
      r.total < 0 &&
      r.total > base.total &&
      r.green === base.green &&
      r.downside_rms > base.downside_rms
    )
      warnings.push(
        'Core lost less than the original group, with the same number of winning weeks and larger downside. Try the adverse execution test.',
      )
    else if (scenario.startsWith('limited'))
      warnings.push(
        'This test uses the least favorable hourly price and rejects orders above the volume cap. It still assumes a fill is possible.',
      )
    else
      warnings.push(
        'Prices come from later prints. Order book depth and tradability at these prices are unknown.',
      )
  }
  $('caveat').textContent = warnings.join(' ')
  $('scrub').max = r.levels.length - 1
  $('scrub').value = r.levels.length - 1
  plot(r.levels.length - 1)
  weekly(r)
  activity(r)
  $('groups').innerHTML = Object.entries(cases)
    .map(
      ([k, t]) =>
        '<tr class="' +
        (k === chosen ? 'picked' : '') +
        '"><td>' +
        nice(k) +
        '</td><td>' +
        color(t.total) +
        '</td><td>' +
        t.green +
        '/' +
        t.weeks +
        '</td><td>' +
        formatDip(t.downside_rms) +
        '</td><td>' +
        (t.sortino == null ? '—' : t.sortino.toFixed(2)) +
        '</td><td>' +
        pct(t.worst) +
        '</td><td>' +
        pct(t.drawdown) +
        '</td><td>' +
        t.unscored +
        '</td></tr>',
    )
    .join('')
}
const hour = (t) => new Date(t * 1000).toISOString().slice(0, 16).replace('T', ' ')
const screenReason = {
  depth: 'Too little depth',
  turnover: 'Low turnover',
  spread: 'Wide spread',
  eligible: 'Eligible',
  'no breakout': 'No breakout',
  'short or gapped history': 'Incomplete history',
  'no closed bar': 'No recent print',
  'no ranking book': 'Missing quote',
  'invalid book': 'Invalid quote',
  'no variation': 'No variation',
}
function showScreen() {
  const screen = bundle.sample.screens[$('screen-time').value]
  const rows = $('screen-rows')
  rows.replaceChildren()
  const list = Object.entries(screen.pairs).filter(([symbol]) => picked.has(symbol))
  if (!list.length) {
    $('screen-note').textContent = 'Select at least one available pair.'
    return
  }
  const passed = ([, c]) => c.reason === 'eligible'
  list.sort(
    (a, b) =>
      Number(passed(b)) - Number(passed(a)) ||
      (b[1].score || 0) - (a[1].score || 0) ||
      (a[0] < b[0] ? -1 : 1),
  )
  $('screen-note').textContent =
    nice(chosen) +
    ' · ' +
    list.filter(passed).length +
    ' of ' +
    list.length +
    ' eligible before portfolio checks · Period ended ' +
    hour(list[0][1].at) +
    ' UTC'
  for (const [symbol, c] of list) {
    const row = rows.insertRow()
    const missing = c.missing.map((k) => (k === '60' || k === '1440' ? 'bars' : k))
    const values = [
      symbol,
      missing.includes('bars') ? 'Bars unavailable' : screenReason[c.reason] || c.reason,
      missing.join(', ') || '—',
      c.breakout == null ? '—' : pct(c.breakout),
      c.spread_bps == null ? '—' : number(c.spread_bps, 1),
      c.turnover == null ? '—' : gbp(c.turnover),
      c.volatility == null ? '—' : formatDip(c.volatility),
      c.score == null ? '—' : number(c.score, 3),
    ]
    if (c.reason === 'eligible') row.className = 'picked'
    for (const value of values) row.insertCell().textContent = value
  }
}
function observations() {
  const sample = bundle.sample
  if (!sample) return
  $('sample').hidden = false
  $('screen-link').hidden = false
  const picker = $('screen-time')
  sample.screens.forEach((r, i) => {
    const label = r.cadence === 'daily' ? 'Daily' : 'Hourly'
    picker.add(new Option(label + ' · ' + hour(r.at) + ' UTC', i))
  })
  picker.selectedIndex = sample.screens.length - 1
  picker.addEventListener('change', showScreen)
  $('samplebody').innerHTML =
    '<p class="spaced">' +
    hour(sample.start) +
    ' through ' +
    hour(sample.start + (sample.rounds - 1) * 3600) +
    ' UTC · ' +
    (sample.full_coverage ? 'Complete inputs' : 'Incomplete inputs') +
    '</p><p class="spaced">' +
    sample.rounds +
    ' of ' +
    sample.hours +
    ' hourly rounds sealed. These fixed groups use later public depth samples. None covers a full week. A flat balance can reflect missing data.</p><div class="scroll"><table><thead><tr><th>Group</th><th>Hourly fills</th><th>Last value</th><th>Daily fills</th><th>Last value</th></tr></thead><tbody>' +
    controls
      .map((k) => {
        const h = sample.hourly[k],
          d = sample.daily[k]
        return (
          '<tr><td>' +
          nice(k) +
          '</td><td>' +
          h.fills +
          '</td><td>' +
          gbp(h.value, 2) +
          '</td><td>' +
          d.fills +
          '</td><td>' +
          gbp(d.value, 2) +
          '</td></tr>'
        )
      })
      .join('') +
    '</tbody></table></div><p class="note spaced">' +
    sample.issues +
    ' data issues across the run. An unpriced position never counts as cash.</p>'
}
for (const k of controls) {
  const b = document.createElement('button')
  b.dataset.k = k
  b.innerHTML = nice(k) + '<span>' + allowed(k).length + ' pairs</span>'
  b.addEventListener('click', () => setGroup(k))
  $('scope').append(b)
}
for (const s in market) {
  const item = document.createElement('label'),
    box = document.createElement('input')
  box.type = 'checkbox'
  box.value = s
  box.disabled = !pairs.includes(s)
  box.setAttribute('aria-label', s)
  box.addEventListener('change', () => {
    chosen = 'custom'
    if (box.checked) picked.add(s)
    else picked.delete(s)
    update()
  })
  item.append(box, document.createTextNode(s.split('/')[0]))
  $('coins').append(item)
}
$('basket').open = window.innerWidth >= 790
$('clear').addEventListener('click', () => {
  chosen = 'custom'
  picked.clear()
  document.querySelectorAll('#coins input').forEach((c) => (c.checked = false))
  update()
})
for (const key of ['scenario', 'period', 'valuation']) $(key).addEventListener('change', update)
$('scrub').addEventListener('input', (e) => plot(Number(e.target.value)))
$('plot').addEventListener('pointermove', (event) => {
  if (!computed) return
  const rect = $('plot').getBoundingClientRect(),
    n = Math.min(1, Math.max(0, (event.clientX - rect.x - 56) / (rect.width - 63)))
  const i = Math.round(n * (computed.levels.length - 1))
  $('scrub').value = i
  plot(i)
})
function weekTip(e) {
  if (e.target.title) $('weekhover').textContent = e.target.title
}
$('calendar').addEventListener('pointerover', weekTip)
$('calendar').addEventListener('click', weekTip)
window.addEventListener('resize', () => plot(Number($('scrub').value)))
observations()
setGroup(chosen)
