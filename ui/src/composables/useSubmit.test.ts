import { beforeEach, describe, expect, it, vi } from 'vitest'
import { useSubmit } from '@/composables/useSubmit'

const { toast, log } = vi.hoisted(() => ({ toast: { error: vi.fn() }, log: vi.fn() }))
vi.mock('vue-sonner', () => ({ toast }))
vi.mock('@/stores/events', () => ({ useEventsStore: () => ({ log }) }))

beforeEach(() => vi.clearAllMocks())

describe('useSubmit', () => {
  it('sets saving while it runs and returns the result', async () => {
    let release!: (v: number) => void
    const s = useSubmit((n: number) => new Promise<number>((r) => (release = () => r(n * 2))), 'failed')
    const done = s.run(21)
    expect(s.saving.value).toBe(true)
    release(0)
    expect(await done).toBe(42)
    expect(s.saving.value).toBe(false)
    expect(s.error.value).toBeNull()
  })

  it('ignores a run while one is in flight', async () => {
    const fn = vi.fn(() => new Promise<void>((r) => setTimeout(r)))
    const s = useSubmit(fn, 'failed')
    const first = s.run()
    expect(await s.run()).toBeUndefined()
    await first
    expect(fn).toHaveBeenCalledTimes(1)
  })

  it('keeps the reason in error, or the failure message without one', async () => {
    const s = useSubmit(async (e: unknown) => Promise.reject(e), 'Save failed.')
    expect(await s.run(new Error('disk full'))).toBeUndefined()
    expect(s.error.value).toBe('disk full')
    await s.run('?')
    expect(s.error.value).toBe('Save failed.')
    expect(s.saving.value).toBe(false)
    expect(toast.error).not.toHaveBeenCalled()
  })

  it('clears the last error on the next run', async () => {
    let fail = true
    const s = useSubmit(async () => {
      if (fail) throw new Error('no')
    }, 'failed')
    await s.run()
    fail = false
    await s.run()
    expect(s.error.value).toBeNull()
  })

  it('toasts and logs with notify, leaving error unset', async () => {
    const s = useSubmit(() => Promise.reject(new Error('gone')), () => "Couldn't pair A", { notify: true, nodeId: () => 'a' })
    await s.run()
    expect(s.error.value).toBeNull()
    expect(toast.error).toHaveBeenCalledWith("Couldn't pair A", { description: 'gone' })
    expect(log).toHaveBeenCalledWith('error', "Couldn't pair A", { node_id: 'a', detail: 'gone' })
  })
})
