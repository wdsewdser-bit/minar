import { createMemo, createSignal, type JSX, Show } from 'solid-js'
import type { MinarController } from '../kernel/store.ts'
import { serverText } from '../protocol/i18n/serverText.ts'
import { bi } from '../theme/i18n.ts'
import { BrandMark, Btn, ErrorAlert } from './Primitives.tsx'

export interface AuthGateProps {
  readonly controller: MinarController
}

export function AuthGate(props: AuthGateProps): JSX.Element {
  const [codeDraft, setCodeDraft] = createSignal('')
  const [localError, setLocalError] = createSignal<string | null>(null)
  const [busyAction, setBusyAction] = createSignal<'local' | 'pair' | null>(null)

  const errorMessage = createMemo(() => localError() ?? props.controller.authError())

  const handleLocalConnect = async (): Promise<void> => {
    if (busyAction() !== null) return
    setLocalError(null)
    setBusyAction('local')
    try {
      const auth = await props.controller.start()
      if (auth.mode === 'unauthenticated' && !props.controller.authError()) {
        setLocalError(
          bi(
            'Automatic sign-in was unavailable. Enter an access token or pairing code.',
            '未自动登录，请输入访问令牌或配对码。',
          ),
        )
      }
    } catch (err) {
      if (!props.controller.authError()) {
        setLocalError(err instanceof Error ? err.message : String(err))
      }
    } finally {
      setBusyAction(null)
    }
  }

  const handlePairSubmit = async (): Promise<void> => {
    if (busyAction() !== null) return
    const trimmedCode = codeDraft().trim()
    if (!trimmedCode) {
      setLocalError(bi('Enter an access token or pairing code.', '请输入访问令牌或配对码。'))
      return
    }
    setLocalError(null)
    setBusyAction('pair')
    try {
      await props.controller.pair(trimmedCode)
    } catch (err) {
      if (!props.controller.authError()) {
        setLocalError(err instanceof Error ? err.message : String(err))
      }
    } finally {
      setBusyAction(null)
    }
  }

  return (
    <div class="flex h-full w-full items-center justify-center bg-frame p-6">
      <form
        aria-label={bi('Connect to Minar', '连接到 Minar')}
        onSubmit={(e) => {
          e.preventDefault()
          void handlePairSubmit()
        }}
        class="flex w-full max-w-[400px] flex-col gap-4 rounded-[12px] border border-line bg-paper p-6 shadow-pop"
      >
        <div class="flex items-center gap-2.5">
          <BrandMark size={26} />
          <h1 class="m-0 text-[17px] font-semibold text-title">
            {bi('Connect to Minar', '连接到 Minar')}
          </h1>
        </div>

        <label class="flex flex-col gap-1.5">
          <span class="text-[12px] font-medium text-title">
            {bi('Access token / pairing code', '访问令牌 / 配对码')}
          </span>
          <input
            type="text"
            value={codeDraft()}
            onInput={(e) => {
              setLocalError(null)
              setCodeDraft(e.currentTarget.value)
            }}
            placeholder={bi(
              'Enter a pairing code or 64-character access token',
              '输入配对码或 64 位访问令牌',
            )}
            autocomplete="off"
            spellcheck={false}
            data-testid="auth-code-input"
            aria-label={bi('Access token / pairing code', '访问令牌 / 配对码')}
            class="h-9 rounded-[8px] border border-edge bg-raised px-3 font-mono text-[13px] text-title placeholder:text-muted focus:border-accent"
          />
        </label>

        <Show when={errorMessage()}>
          {(msg) => (
            <div data-testid="auth-error">
              <ErrorAlert message={serverText(msg())} />
            </div>
          )}
        </Show>

        <div class="mt-1 flex items-center justify-end gap-2">
          <Btn
            label={
              busyAction() === 'local'
                ? bi('Connecting…', '连接中…')
                : bi('Local sign-in', '本机登录')
            }
            variant="default"
            size="tall"
            surface="paper"
            disabled={busyAction() !== null}
            testID="auth-local-btn"
            onPress={() => void handleLocalConnect()}
          />
          <Btn
            label={busyAction() === 'pair' ? bi('Pairing…', '配对中…') : bi('Pair', '配对')}
            variant="solid"
            size="tall"
            disabled={busyAction() !== null}
            testID="auth-submit"
            onPress={() => void handlePairSubmit()}
          />
        </div>
      </form>
    </div>
  )
}
