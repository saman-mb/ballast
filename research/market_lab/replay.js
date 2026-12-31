'use strict'
// Each immutable cell contains the daily close, final-hour coverage, then
// the later hourly open, high, low and volume, followed by an exit flag.
// Eligible rows append exclusion bits, rank score and unknown-risk bits.
// Determine the full order list before accessing any execution field.
function simulate(data, selection, recent, scenario, proxy = false) {
  const { pairs, policy, fee, slip, frames, first } = data
  const active = pairs.map((name, i) => (selection.includes(name) ? i : -1)).filter((i) => i >= 0)
  if (!active.length) throw new Error('Choose at least one available pair')
  const begin = recent ? (data.recent - first) / 86400 : 0
  const gated = scenario !== 'raw',
    limited = scenario.startsWith('limited')
  const mult = Number(scenario === 'limited-2' ? 2 : scenario) || 1
  // Stress changes realized charges. The prior ranking uses quoted costs.
  const score = 8
  const paid = fee * mult,
    drag = (slip + policy.proxy_spread_bps / 20000) * mult
  const fills = [],
    levels = [],
    returns = {},
    blocks = {},
    unfilled = {},
    earn = {},
    held = new Map()
  let cash = policy.initial_cash_gbp,
    peak = cash,
    dd = 0,
    gaps = 0,
    turn = 0,
    fees = 0,
    thin = 0,
    rejected = 0
  const inc = (map, k) => {
    map[k] = (map[k] || 0) + 1
  }
  for (let d = begin; d < frames.length; d++) {
    const at = first + d * 86400,
      f = frames[d]
    let value = cash
    for (const [i, lot] of held) {
      const price = f[i][0]
      if (price === null || (!proxy && !f[i][1])) {
        value = null
        break
      }
      value += lot.units * (price * (1 - drag)) * (1 - paid)
    }
    if (value === null) gaps++
    else {
      peak = Math.max(peak, value)
      dd = Math.min(dd, value / peak - 1)
    }
    levels.push([at, value])
    if (d === frames.length - 1) {
      for (const [i, lot] of held)
        earn[pairs[i]] =
          f[i][0] && (proxy || f[i][1])
            ? earn[pairs[i]] + lot.units * (f[i][0] * (1 - drag)) * (1 - paid)
            : null
      break
    }
    const slots = Math.min(policy.capacity - held.size, Math.floor(cash / policy.ticket_gbp))
    const candidates = active.filter((i) => !held.has(i) && f[i].length > 7)
    const byName = (i, j) => (pairs[i] < pairs[j] ? -1 : 1)
    candidates.sort((a, b) => f[b][score] - f[a][score] || byName(a, b))
    let mask = 0
    const sells = [],
      buys = []
    for (const [i, lot] of held) {
      mask |= 1 << i
      if (lot.pending || f[i][6]) sells.push(i)
    }
    for (const i of candidates) {
      if (buys.length >= slots) {
        inc(blocks, 'capacity')
        continue
      }
      if (gated && mask & f[i][7]) {
        inc(blocks, mask & f[i][9] ? 'unknown correlation' : 'correlation')
        continue
      }
      buys.push(i)
      mask |= 1 << i
    }
    for (const i of sells.sort(byName).concat(buys)) {
      const buy = !held.has(i),
        symbol = pairs[i],
        row = f[i]
      const raw = row[limited ? (buy ? 3 : 4) : 2]
      if (!buy) held.get(i).pending = true
      if (raw === null) {
        inc(unfilled, 'missing price')
        continue
      }
      const price = raw * (buy ? 1 + drag : 1 - drag)
      const units = buy ? policy.ticket_gbp / ((1 + paid) * price) : held.get(i).units
      const share = units / row[5]
      if (limited && share > policy.hourly_participation) {
        inc(unfilled, 'hourly participation')
        rejected++
        continue
      }
      const gross = units * price,
        charge = gross * paid,
        delta = buy ? -(gross + charge) : gross - charge
      if (buy) held.set(i, { units, pending: false })
      else held.delete(i)
      cash += delta
      fees += charge
      turn += gross
      thin += Number(share > 1)
      earn[symbol] = (earn[symbol] || 0) + delta
      fills.push({
        at,
        symbol,
        side: buy ? 'buy' : 'sell',
        price,
        units,
        fee_gbp: charge,
        cash_gbp: cash,
        share_of_hour: share,
      })
    }
  }
  let green = 0,
    flat = 0,
    red = 0,
    unscored = 0,
    sum = 0,
    loss = 0,
    growth = 1,
    worst = Infinity
  for (let i = 0; i + 7 < levels.length; i++) {
    const [at, val] = levels[i]
    if ((at / 86400) % 7 !== 4) continue
    const key = new Date(at * 1000).toISOString().slice(0, 10)
    if (levels.slice(i, i + 8).some((x) => x[1] === null)) {
      unscored++
      returns[key] = null
      continue
    }
    const r = levels[i + 7][1] / val - 1
    returns[key] = r
    sum += r
    growth *= 1 + r
    worst = Math.min(worst, r)
    if (r === 0) flat++
    else if (r > 0) green++
    else {
      red++
      loss += r * r
    }
  }
  const weeks = green + flat + red + unscored,
    last = levels.at(-1)[1]
  return {
    total: last === null ? null : last / levels[0][1] - 1,
    drawdown: gaps ? null : dd,
    green,
    flat,
    red,
    unscored,
    weeks,
    downside_rms: unscored ? null : Math.sqrt(loss / weeks),
    sortino: unscored || !loss ? null : sum / weeks / Math.sqrt(loss / weeks),
    geometric: unscored ? null : growth ** (1 / weeks) - 1,
    worst: unscored ? null : worst,
    returns,
    levels,
    fills,
    gaps,
    turnover_gbp: turn,
    fees_gbp: fees,
    unfilled,
    cash_gbp: cash,
    earn,
    held: [...held.keys()].map((i) => pairs[i]),
    blocks,
    exceeded_hour_volume: thin,
    rejected,
  }
}
if (typeof module !== 'undefined') module.exports = { simulate }
