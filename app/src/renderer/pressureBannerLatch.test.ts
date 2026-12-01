import { describe, expect, it } from 'vitest'
import {
  PRESSURE_BANNER_HIDE_AFTER_MS,
  PRESSURE_BANNER_SHOW_AFTER_MS,
  initialBannerLatch,
  sameMemoryBanner,
  stepBannerLatch,
  type BannerLatch,
} from './pressureBannerLatch'

const critical = { level: 'critical' as const, currentKb: 8_000_000, budgetKb: 8_000_000, blocked: false }

function run(activeAt: Array<[number, typeof critical | null]>): BannerLatch<typeof critical> {
  let latch = initialBannerLatch<typeof critical>()
  for (const [now, active] of activeAt) latch = stepBannerLatch(latch, active, now)
  return latch
}

describe('pressure banner latch', () => {
  it('keeps a one-second critical blip hidden', () => {
    const latch = run([[0, critical], [1_000, critical], [1_001, null]])
    expect(latch.shown).toBeNull()
  })

  it('shows only after the signal has stayed active for the show window', () => {
    const started = stepBannerLatch(initialBannerLatch(), critical, 0)
    const early = stepBannerLatch(started, critical, PRESSURE_BANNER_SHOW_AFTER_MS - 1)
    expect(early.shown).toBeNull()
    const shown = stepBannerLatch(early, critical, PRESSURE_BANNER_SHOW_AFTER_MS)
    expect(shown.shown).toEqual(critical)
  })

  it('holds the last snapshot through the hide window and drops it after', () => {
    let latch = stepBannerLatch(initialBannerLatch(), critical, 0)
    latch = stepBannerLatch(latch, critical, PRESSURE_BANNER_SHOW_AFTER_MS)
    const started = PRESSURE_BANNER_SHOW_AFTER_MS
    const hiding = stepBannerLatch(latch, null, started + 1)
    expect(hiding.shown).toEqual(critical)
    const still = stepBannerLatch(hiding, null, started + PRESSURE_BANNER_HIDE_AFTER_MS - 1)
    expect(still.shown).toEqual(critical)
    const gone = stepBannerLatch(still, null, started + 1 + PRESSURE_BANNER_HIDE_AFTER_MS)
    expect(gone.shown).toBeNull()
  })

  it('cancels a pending hide when the signal returns', () => {
    let latch = stepBannerLatch(initialBannerLatch<typeof critical>(), critical, 0)
    latch = stepBannerLatch(latch, critical, PRESSURE_BANNER_SHOW_AFTER_MS)
    latch = stepBannerLatch(latch, null, PRESSURE_BANNER_SHOW_AFTER_MS + 1_000)
    const back = stepBannerLatch(latch, { ...critical, currentKb: 8_100_000 }, PRESSURE_BANNER_SHOW_AFTER_MS + 2_000)
    expect(back.shown?.level).toBe('critical')
    expect(back.clearSince).toBeNull()
    const later = stepBannerLatch(back, null, PRESSURE_BANNER_SHOW_AFTER_MS + 2_000 + PRESSURE_BANNER_HIDE_AFTER_MS - 1)
    expect(later.shown?.level).toBe('critical')
  })

  it('ignores kilobyte jitter on a critical banner and notices a warning label change', () => {
    expect(sameMemoryBanner(critical, { ...critical, currentKb: critical.currentKb + 50_000 })).toBe(true)
    const warning = { level: 'warning' as const, currentKb: 512 * 1024, budgetKb: 8_000_000, blocked: false }
    expect(sameMemoryBanner(warning, { ...warning, currentKb: warning.currentKb + 100 })).toBe(true)
    expect(sameMemoryBanner(warning, { ...warning, currentKb: 700 * 1024 })).toBe(false)
  })
})
