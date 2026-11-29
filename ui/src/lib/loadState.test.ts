import { describe, expect, it } from 'vitest'
import { nodeLoadErrors, perNodeMap } from '@/lib/loadState'

describe('perNodeMap', () => {
  it('forgets other nodes, then loads each given node', async () => {
    const values = new Map([
      ['a', 1],
      ['gone', 2],
    ])
    const errors = nodeLoadErrors()
    await errors.track('gone', () => Promise.reject(new Error('down')))
    const loaded: string[] = []
    const load = perNodeMap(
      async (id) => {
        loaded.push(id)
        values.set(id, 10)
      },
      { keep: [values], errors },
    )
    await load(['a', 'b'])
    expect(loaded.sort()).toEqual(['a', 'b'])
    expect([...values]).toEqual([
      ['a', 10],
      ['b', 10],
    ])
    expect(errors.errors.size).toBe(0)
  })
})
