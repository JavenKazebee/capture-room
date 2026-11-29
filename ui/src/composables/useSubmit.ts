import { ref, toValue, type MaybeRefOrGetter } from 'vue'
import { errorMessage } from '@/composables/useApi'
import { notifyError } from '@/lib/notify'

/**
 * A form's save (or any one-at-a-time action): `run` calls `fn` while `saving` is set, and
 * ignores calls while one is in flight. A failure never throws: `run` resolves to
 * `undefined` and, by default, `error` holds the server's reason, or `failureMsg` when it
 * gave none. With `notify`, the failure is toasted and logged under the title `failureMsg`
 * instead, for actions with no form to show it in. `error` is writable, so a form puts its
 * own validation message there too.
 */
export function useSubmit<A extends unknown[], T>(
  fn: (...args: A) => Promise<T>,
  failureMsg: MaybeRefOrGetter<string>,
  opts: { notify?: boolean; nodeId?: MaybeRefOrGetter<string | null> } = {},
) {
  const saving = ref(false)
  const error = ref<string | null>(null)

  async function run(...args: A): Promise<T | undefined> {
    if (saving.value) return undefined
    saving.value = true
    error.value = null
    try {
      return await fn(...args)
    } catch (e) {
      if (opts.notify) notifyError(toValue(failureMsg), e, toValue(opts.nodeId) ?? null)
      else error.value = errorMessage(e, toValue(failureMsg))
      return undefined
    } finally {
      saving.value = false
    }
  }

  return { saving, error, run }
}
