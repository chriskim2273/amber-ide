const WIDTH = 56
const HEIGHT = 16

/** The last five minutes of one value. `top` is what a full line stands for;
 *  higher values raise it. The figure next to it says what is current. */
export function Sparkline({ points, top, title }: { points: readonly number[] | undefined; top: number; title: string }): JSX.Element {
  const values = points ?? []
  const highest = Math.max(top, 1, ...values)
  const step = WIDTH / Math.max(values.length - 1, 1)
  const line = values.map((value, index) => `${(index * step).toFixed(1)},${(HEIGHT - 1 - (value / highest) * (HEIGHT - 2)).toFixed(1)}`).join(' ')
  return (
    <svg className="sparkline" width={WIDTH} height={HEIGHT} viewBox={`0 0 ${WIDTH} ${HEIGHT}`} aria-hidden="true">
      <title>{title}</title>
      <rect width={WIDTH} height={HEIGHT} fill="transparent" />
      {values.length > 1 && <polyline points={line} />}
    </svg>
  )
}
