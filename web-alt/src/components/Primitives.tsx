import { ContextMenu } from '@kobalte/core/context-menu'
import { Dialog } from '@kobalte/core/dialog'
import { DropdownMenu } from '@kobalte/core/dropdown-menu'
import { HoverCard } from '@kobalte/core/hover-card'
import { Popover } from '@kobalte/core/popover'
import { Switch } from '@kobalte/core/switch'
import { Tooltip } from '@kobalte/core/tooltip'
import { For, type JSX, Show } from 'solid-js'
import { bi } from '../theme/i18n.ts'
import { BrandMark, Icon, type IconName } from './Icon.tsx'

export { BrandMark }

export type SurfaceKind = 'frame' | 'paper' | 'raised'
export type BadgeTone = 'neutral' | 'attn' | 'ok' | 'bad' | 'running'
export type StatusTone = 'ok' | 'running' | 'attn' | 'bad' | 'muted'
export type MeterTone = 'accent' | 'hud' | 'attn' | 'bad' | 'ok' | 'muted'

const HOVER_SURFACE: Readonly<Record<SurfaceKind, string>> = {
  frame: 'hover:bg-hover-frame active:bg-press-frame',
  paper: 'hover:bg-hover-paper active:bg-press-paper',
  raised: 'hover:bg-hover-raised active:bg-press-raised',
}

const ACTIVE_SURFACE: Readonly<Record<SurfaceKind, string>> = {
  frame: 'bg-press-frame text-title',
  paper: 'bg-press-paper text-title',
  raised: 'bg-press-raised text-title',
}

// ── Tooltip ──────────────────────────────────────────────────────────────────

export interface WithTooltipProps {
  readonly text?: string
  readonly placement?: 'top' | 'bottom' | 'left' | 'right'
  readonly children: JSX.Element
}

export function WithTooltip(props: WithTooltipProps): JSX.Element {
  return (
    <Show when={props.text} fallback={props.children}>
      {(tip) => (
        <Tooltip openDelay={350} closeDelay={60} placement={props.placement ?? 'top'} gutter={6}>
          <Tooltip.Trigger as="span" class="inline-flex">
            {props.children}
          </Tooltip.Trigger>
          <Tooltip.Portal>
            <Tooltip.Content class="ui-tooltip-content z-50 rounded-[7px] border border-line bg-raised px-2 py-1 text-[11px] font-medium leading-4 text-title shadow-pop select-none">
              {tip()}
            </Tooltip.Content>
          </Tooltip.Portal>
        </Tooltip>
      )}
    </Show>
  )
}

export interface InfoHoverCardProps {
  readonly trigger: JSX.Element
  readonly children: JSX.Element
  readonly placement?: 'top' | 'top-start' | 'top-end' | 'bottom' | 'bottom-start' | 'bottom-end'
  readonly width?: number
  readonly testID?: string
}

/** Structured L1 hover disclosure card (two-column telemetry breakdowns without flat single-line tooltip clutter). */
export function InfoHoverCard(props: InfoHoverCardProps): JSX.Element {
  return (
    <HoverCard
      openDelay={200}
      closeDelay={100}
      placement={props.placement ?? 'top-start'}
      gutter={8}
    >
      <HoverCard.Trigger as="span" class="inline-flex">
        {props.trigger}
      </HoverCard.Trigger>
      <HoverCard.Portal>
        <HoverCard.Content
          data-testid={props.testID}
          style={{ width: `${props.width ?? 248}px` }}
          class="ui-pop-content z-50 flex flex-col gap-2 rounded-[10px] border border-line bg-raised p-3 text-[12px] text-ink shadow-pop outline-none select-none"
        >
          {props.children}
        </HoverCard.Content>
      </HoverCard.Portal>
    </HoverCard>
  )
}

export function HoverMetricRow(props: {
  readonly label: string
  readonly value: string
  readonly valueClass?: string
}): JSX.Element {
  return (
    <div class="flex items-center justify-between gap-3 text-[11.5px] leading-[18px]">
      <span class="shrink-0 text-muted">{props.label}</span>
      <span class={`truncate font-medium tabular-nums ${props.valueClass ?? 'text-title'}`}>
        {props.value}
      </span>
    </div>
  )
}

// ── Buttons ──────────────────────────────────────────────────────────────────

export interface BtnProps {
  readonly label?: string
  readonly iconName?: IconName
  readonly iconSize?: number
  readonly variant?: 'solid' | 'default' | 'ghost' | 'bad'
  readonly size?: 'sm' | 'md' | 'tall'
  readonly surface?: SurfaceKind
  readonly disabled?: boolean
  readonly testID?: string
  readonly accessibilityLabel?: string
  readonly class?: string
  readonly onPress?: () => void
}

export function Btn(props: BtnProps): JSX.Element {
  const variant = (): 'solid' | 'default' | 'ghost' | 'bad' => props.variant ?? 'default'
  const size = (): 'sm' | 'md' | 'tall' => props.size ?? 'md'
  const surface = (): SurfaceKind => props.surface ?? 'paper'

  const sizeClass = (): string => {
    switch (size()) {
      case 'sm':
        return 'h-[26px] px-2.5 text-[12px] gap-1.5'
      case 'tall':
        return 'h-[34px] px-3.5 text-[13px] gap-2'
      default:
        return 'h-[28px] px-2.5 text-[13px] gap-1.5'
    }
  }

  const variantClass = (): string => {
    switch (variant()) {
      case 'solid':
        return 'bg-solid text-on-solid shadow-control hover:bg-solid-hover active:bg-solid-press rounded-[var(--ui-radius-cta)]'
      case 'bad':
        return 'bg-bad text-paper shadow-control hover:bg-bad-hover rounded-[var(--ui-radius-cta)]'
      case 'ghost':
        return `bg-transparent text-ink hover:text-title rounded-[7px] ${HOVER_SURFACE[surface()]}`
      default:
        return 'border border-edge bg-raised text-title shadow-control hover:bg-hover-raised active:bg-press-raised rounded-[var(--ui-radius-cta)]'
    }
  }

  return (
    <button
      type="button"
      data-testid={props.testID}
      aria-label={props.accessibilityLabel ?? props.label}
      disabled={props.disabled}
      onClick={() => props.onPress?.()}
      class={`inline-flex shrink-0 cursor-pointer items-center justify-center font-medium leading-none transition-[background-color,color,border-color,transform,opacity] duration-150 active:scale-[0.97] select-none disabled:cursor-default disabled:opacity-45 disabled:active:scale-100 ${sizeClass()} ${variantClass()} ${props.class ?? ''}`}
    >
      <Show when={props.iconName}>
        {(name) => <Icon name={name()} size={props.iconSize ?? (size() === 'sm' ? 13 : 14)} />}
      </Show>
      <Show when={props.label}>{(lbl) => <span class="truncate">{lbl()}</span>}</Show>
    </button>
  )
}

export interface IconBtnProps {
  readonly iconName: IconName
  readonly iconSize?: number
  readonly size?: 'sm' | 'md'
  readonly surface?: SurfaceKind
  readonly active?: boolean
  readonly disabled?: boolean
  readonly tooltip?: string
  readonly testID?: string
  readonly accessibilityLabel: string
  readonly class?: string
  readonly onPress?: () => void
}

export function IconBtn(props: IconBtnProps): JSX.Element {
  const size = (): 'sm' | 'md' => props.size ?? 'md'
  const surface = (): SurfaceKind => props.surface ?? 'paper'

  const buttonEl = (
    <button
      type="button"
      data-testid={props.testID}
      aria-label={props.accessibilityLabel}
      aria-pressed={props.active}
      disabled={props.disabled}
      onClick={() => props.onPress?.()}
      class={`inline-flex shrink-0 cursor-pointer items-center justify-center rounded-[7px] transition-[background-color,color,transform,opacity] duration-150 active:scale-[0.95] disabled:cursor-default disabled:opacity-40 disabled:active:scale-100 ${
        size() === 'sm' ? 'h-6 w-6' : 'h-7 w-7'
      } ${
        props.active
          ? ACTIVE_SURFACE[surface()]
          : `bg-transparent text-muted hover:text-title ${HOVER_SURFACE[surface()]}`
      } ${props.class ?? ''}`}
    >
      <Icon name={props.iconName} size={props.iconSize ?? (size() === 'sm' ? 14 : 15)} />
    </button>
  )

  return <WithTooltip text={props.tooltip}>{buttonEl}</WithTooltip>
}

export interface CircleActionBtnProps {
  readonly iconName: IconName
  readonly iconSize?: number
  readonly size?: number
  readonly disabled?: boolean
  readonly tooltip?: string
  readonly testID?: string
  readonly accessibilityLabel: string
  readonly onPress?: () => void
}

export function CircleActionBtn(props: CircleActionBtnProps): JSX.Element {
  const dim = (): number => props.size ?? 32
  const buttonEl = (
    <button
      type="button"
      data-testid={props.testID}
      aria-label={props.accessibilityLabel}
      disabled={props.disabled}
      onClick={() => props.onPress?.()}
      style={{ width: `${dim()}px`, height: `${dim()}px` }}
      class="inline-flex shrink-0 cursor-pointer items-center justify-center rounded-full bg-solid text-on-solid shadow-control transition-[background-color,transform,opacity] duration-150 hover:bg-solid-hover active:scale-[0.94] active:bg-solid-press disabled:cursor-default disabled:opacity-38 disabled:active:scale-100"
    >
      <Icon name={props.iconName} size={props.iconSize ?? 15} />
    </button>
  )
  return <WithTooltip text={props.tooltip}>{buttonEl}</WithTooltip>
}

// ── Indicators ───────────────────────────────────────────────────────────────

const BADGE_CLASSES: Readonly<Record<BadgeTone, string>> = {
  neutral: 'bg-hover-paper text-muted',
  attn: 'bg-attn-bg text-attn-text',
  ok: 'bg-ok-bg text-ok',
  bad: 'bg-bad-bg text-bad',
  running: 'bg-running-bg text-running',
}

export function Badge(props: {
  readonly label: string
  readonly tone?: BadgeTone
  readonly class?: string
}): JSX.Element {
  return (
    <span
      class={`inline-flex h-[18px] shrink-0 items-center rounded-full px-1.5 text-[11px] font-medium leading-none tabular-nums ${
        BADGE_CLASSES[props.tone ?? 'neutral']
      } ${props.class ?? ''}`}
    >
      {props.label}
    </span>
  )
}

const DOT_CLASSES: Readonly<Record<StatusTone, string>> = {
  ok: 'bg-ok',
  running: 'bg-running ui-dot-pulse',
  attn: 'bg-attn',
  bad: 'bg-bad',
  muted: 'bg-box',
}

export function StatusDot(props: {
  readonly tone: StatusTone
  readonly size?: number
}): JSX.Element {
  const px = (): number => props.size ?? 6
  return (
    <span
      aria-hidden="true"
      style={{ width: `${px()}px`, height: `${px()}px` }}
      class={`inline-block shrink-0 rounded-full ${DOT_CLASSES[props.tone]}`}
    />
  )
}

const METER_CLASSES: Readonly<Record<MeterTone, string>> = {
  accent: 'bg-accent',
  hud: 'bg-hud-context',
  attn: 'bg-attn',
  bad: 'bg-bad',
  ok: 'bg-ok',
  muted: 'bg-box',
}

export function MeterBar(props: {
  readonly value: number
  readonly tone?: MeterTone
  readonly height?: number
  readonly class?: string
  readonly accessibilityLabel?: string
}): JSX.Element {
  const clamped = (): number => Math.max(0, Math.min(100, props.value))
  const h = (): number => props.height ?? 5
  return (
    <div
      role="progressbar"
      aria-label={props.accessibilityLabel}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={Math.round(clamped())}
      style={{ height: `${h()}px` }}
      class={`w-full overflow-hidden rounded-full bg-line ${props.class ?? ''}`}
    >
      <div
        style={{ width: `${clamped()}%` }}
        class={`h-full rounded-full transition-[width] duration-200 ${METER_CLASSES[props.tone ?? 'accent']}`}
      />
    </div>
  )
}

const RING_STROKE: Readonly<Record<MeterTone, string>> = {
  accent: 'var(--ui-accent)',
  hud: 'var(--ui-hud-context)',
  attn: 'var(--ui-attn)',
  bad: 'var(--ui-bad)',
  ok: 'var(--ui-ok)',
  muted: 'var(--ui-muted)',
}

export type ControlWidth = 'auto' | 'xs' | 'sm' | 'md' | 'lg' | 'full'

export const CONTROL_WIDTH_CLASS: Readonly<Record<ControlWidth, string>> = {
  auto: '',
  xs: 'w-[96px] shrink-0',
  sm: 'w-[148px] shrink-0',
  md: 'w-[244px] shrink-0',
  lg: 'w-[296px] shrink-0',
  full: 'w-full',
}

/** Genuine SVG circular progress gauge primitive (replaces flat dots for percentage telemetry). */
export function ProgressRing(props: {
  readonly value: number
  readonly tone?: MeterTone
  readonly size?: number
  readonly strokeWidth?: number
  readonly testID?: string
  readonly accessibilityLabel?: string
  readonly class?: string
}): JSX.Element {
  const pct = (): number =>
    Math.min(100, Math.max(0, Number.isFinite(props.value) ? props.value : 0))
  const dim = (): number => props.size ?? 14
  const sw = (): number => props.strokeWidth ?? 2.1
  const radius = (): number => 9 - sw() / 2
  const circumference = (): number => 2 * Math.PI * radius()
  const visualPct = (): number => (pct() > 0 && pct() < 4 ? 4 : pct())
  const dashOffset = (): number => circumference() * (1 - visualPct() / 100)

  return (
    <svg
      width={dim()}
      height={dim()}
      viewBox="0 0 18 18"
      aria-hidden={props.accessibilityLabel ? undefined : 'true'}
      aria-label={props.accessibilityLabel}
      data-testid={props.testID ?? 'progress-ring'}
      data-percent={Math.round(pct())}
      class={`shrink-0 ${props.class ?? ''}`}
    >
      <circle
        cx="9"
        cy="9"
        r={radius()}
        fill="none"
        stroke="var(--ui-edge)"
        stroke-width={sw()}
        opacity="0.85"
      />
      <circle
        cx="9"
        cy="9"
        r={radius()}
        fill="none"
        stroke={RING_STROKE[props.tone ?? 'accent']}
        stroke-width={sw()}
        stroke-linecap="round"
        stroke-dasharray={`${circumference().toFixed(2)}`}
        stroke-dashoffset={`${dashOffset().toFixed(2)}`}
        transform="rotate(-90 9 9)"
        style={{
          transition: 'stroke-dashoffset 220ms var(--ui-ease), stroke 180ms var(--ui-ease)',
        }}
      />
    </svg>
  )
}

export function KbdHint(props: { readonly keys: readonly string[] }): JSX.Element {
  return (
    <span class="inline-flex shrink-0 items-center gap-0.5 select-none">
      <For each={props.keys}>
        {(k) => (
          <kbd class="inline-flex h-[18px] min-w-[18px] items-center justify-center rounded-[4px] border border-edge bg-paper px-1 font-sans text-[10px] font-medium text-muted">
            {k}
          </kbd>
        )}
      </For>
    </span>
  )
}

export function EmptyNote(props: {
  readonly label: string
  readonly iconName?: IconName
  readonly testID?: string
  readonly class?: string
}): JSX.Element {
  return (
    <div
      data-testid={props.testID}
      class={`flex flex-col items-center justify-center gap-1.5 py-6 text-center text-[13px] text-muted ${props.class ?? ''}`}
    >
      <Show when={props.iconName}>
        {(name) => <Icon name={name()} size={18} class="text-muted opacity-70" />}
      </Show>
      <span>{props.label}</span>
    </div>
  )
}

// ── SegmentedControl & Switch ────────────────────────────────────────────────

export interface SegmentedOption<T extends string> {
  readonly id: T
  readonly name: string
  readonly disabled?: boolean
}

export function SegmentedControl<T extends string>(props: {
  readonly options: readonly SegmentedOption<T>[]
  readonly value: T
  readonly onChange: (next: T) => void
  readonly size?: 'sm' | 'md'
  readonly disabled?: boolean
  readonly width?: ControlWidth
  readonly testIDPrefix?: string
  readonly accessibilityLabel?: string
  readonly class?: string
}): JSX.Element {
  const sm = (): boolean => props.size === 'sm'
  const widthCls = (): string => CONTROL_WIDTH_CLASS[props.width ?? 'auto']
  return (
    <fieldset
      aria-label={props.accessibilityLabel}
      disabled={props.disabled}
      class={`m-0 inline-flex items-center rounded-[7px] border-0 bg-press-paper p-[2px] ${sm() ? 'h-7' : 'h-8'} ${widthCls()} ${props.class ?? ''}`}
    >
      <For each={props.options}>
        {(opt) => {
          const active = (): boolean => props.value === opt.id
          return (
            <button
              type="button"
              aria-pressed={active()}
              disabled={opt.disabled || props.disabled}
              data-testid={props.testIDPrefix ? `${props.testIDPrefix}-${opt.id}` : undefined}
              onClick={() => props.onChange(opt.id)}
              class={`inline-flex h-full flex-1 cursor-pointer items-center justify-center rounded-[5px] whitespace-nowrap transition-[background-color,color,box-shadow,transform] duration-150 active:scale-[0.97] select-none disabled:opacity-45 disabled:cursor-default ${
                sm() ? 'px-1.5 text-[11.5px]' : 'px-2.5 text-[12px]'
              } ${
                active()
                  ? 'bg-segment-active font-medium text-title shadow-control'
                  : 'bg-transparent text-muted hover:text-title'
              }`}
            >
              {opt.name}
            </button>
          )
        }}
      </For>
    </fieldset>
  )
}

export function ToggleSwitch(props: {
  readonly checked: boolean
  readonly onChange: (checked: boolean) => void
  readonly disabled?: boolean
  readonly testID?: string
  readonly accessibilityLabel: string
}): JSX.Element {
  return (
    <Switch
      checked={props.checked}
      onChange={props.onChange}
      disabled={props.disabled}
      class="inline-flex shrink-0 items-center"
    >
      <Switch.Input aria-label={props.accessibilityLabel} />
      <Switch.Control
        data-testid={props.testID}
        class={`inline-flex h-[18px] w-[32px] shrink-0 cursor-pointer items-center rounded-full p-[2px] transition-colors duration-200 data-[disabled]:cursor-default data-[disabled]:opacity-45 ${
          props.checked ? 'bg-solid' : 'bg-edge'
        }`}
      >
        <Switch.Thumb
          class={`block h-[14px] w-[14px] rounded-full bg-raised shadow-control transition-transform duration-200 ease-[var(--ui-ease)] ${
            props.checked ? 'translate-x-[14px]' : 'translate-x-0'
          }`}
        />
      </Switch.Control>
    </Switch>
  )
}

// ── Menus (Kobalte DropdownMenu & ContextMenu) ───────────────────────────────

export interface ActionMenuItem {
  readonly id: string
  readonly label: string
  readonly iconName?: IconName
  readonly checked?: boolean
  readonly destructive?: boolean
  readonly disabled?: boolean
  readonly separatorBefore?: boolean
  readonly testID?: string
  readonly onSelect: () => void
}

export function ActionMenu(props: {
  readonly items: readonly ActionMenuItem[]
  readonly trigger: JSX.Element
  readonly open?: boolean
  readonly onOpenChange?: (open: boolean) => void
  readonly placement?: 'top-start' | 'top-end' | 'bottom-start' | 'bottom-end'
  readonly minWidth?: number
}): JSX.Element {
  return (
    <DropdownMenu
      open={props.open}
      onOpenChange={props.onOpenChange}
      placement={props.placement ?? 'bottom-end'}
      gutter={6}
    >
      <DropdownMenu.Trigger as="span" class="inline-flex">
        {props.trigger}
      </DropdownMenu.Trigger>
      <DropdownMenu.Portal>
        <DropdownMenu.Content
          style={{ 'min-width': `${props.minWidth ?? 164}px` }}
          class="ui-pop-content z-50 rounded-[10px] border border-line bg-raised p-1 shadow-pop outline-none"
        >
          <For each={props.items}>
            {(item) => (
              <>
                <Show when={item.separatorBefore}>
                  <DropdownMenu.Separator class="my-1 h-px border-0 bg-line" />
                </Show>
                <DropdownMenu.Item
                  data-testid={item.testID}
                  disabled={item.disabled}
                  onSelect={() => item.onSelect()}
                  class={`flex h-[30px] cursor-pointer items-center gap-2 rounded-[6px] px-2 text-[13px] transition-colors outline-none select-none data-[disabled]:cursor-default data-[disabled]:opacity-40 data-[highlighted]:bg-hover-raised ${
                    item.destructive ? 'text-bad' : 'text-ink data-[highlighted]:text-title'
                  }`}
                >
                  <Show when={item.iconName}>
                    {(icon) => (
                      <Icon
                        name={icon()}
                        size={14}
                        class={item.destructive ? 'text-bad' : 'text-muted'}
                      />
                    )}
                  </Show>
                  <span class="min-w-0 flex-1 truncate">{item.label}</span>
                  <Show when={item.checked}>
                    <Icon name="check" size={13} class="text-accent" />
                  </Show>
                </DropdownMenu.Item>
              </>
            )}
          </For>
        </DropdownMenu.Content>
      </DropdownMenu.Portal>
    </DropdownMenu>
  )
}

export function ActionContextMenu(props: {
  readonly items: readonly ActionMenuItem[]
  readonly children: JSX.Element
  readonly minWidth?: number
}): JSX.Element {
  return (
    <ContextMenu>
      <ContextMenu.Trigger as="div" class="w-full">
        {props.children}
      </ContextMenu.Trigger>
      <ContextMenu.Portal>
        <ContextMenu.Content
          style={{ 'min-width': `${props.minWidth ?? 160}px` }}
          class="ui-pop-content z-50 rounded-[10px] border border-line bg-raised p-1 shadow-pop outline-none"
        >
          <For each={props.items}>
            {(item) => (
              <>
                <Show when={item.separatorBefore}>
                  <ContextMenu.Separator class="my-1 h-px border-0 bg-line" />
                </Show>
                <ContextMenu.Item
                  data-testid={item.testID}
                  disabled={item.disabled}
                  onSelect={() => item.onSelect()}
                  class={`flex h-[30px] cursor-pointer items-center gap-2 rounded-[6px] px-2 text-[13px] transition-colors outline-none select-none data-[disabled]:cursor-default data-[disabled]:opacity-40 data-[highlighted]:bg-hover-raised ${
                    item.destructive ? 'text-bad' : 'text-ink data-[highlighted]:text-title'
                  }`}
                >
                  <Show when={item.iconName}>
                    {(icon) => (
                      <Icon
                        name={icon()}
                        size={14}
                        class={item.destructive ? 'text-bad' : 'text-muted'}
                      />
                    )}
                  </Show>
                  <span class="min-w-0 flex-1 truncate">{item.label}</span>
                  <Show when={item.checked}>
                    <Icon name="check" size={13} class="text-accent" />
                  </Show>
                </ContextMenu.Item>
              </>
            )}
          </For>
        </ContextMenu.Content>
      </ContextMenu.Portal>
    </ContextMenu>
  )
}

// ── CompactSelect (Kobalte DropdownMenu-backed select) ───────────────────────

export interface SelectOption<T extends string> {
  readonly value: T
  readonly label: string
  readonly meta?: string
}

export function CompactSelect<T extends string>(props: {
  readonly options: readonly SelectOption<T>[]
  readonly value: T
  readonly onChange: (value: T) => void
  readonly size?: 'sm' | 'md'
  readonly width?: ControlWidth
  readonly disabled?: boolean
  readonly minMenuWidth?: number
  readonly testID?: string
  readonly accessibilityLabel?: string
  readonly class?: string
}): JSX.Element {
  const current = (): SelectOption<T> | undefined =>
    props.options.find((opt) => opt.value === props.value)
  const labelText = (): string => current()?.label ?? props.value
  const widthCls = (): string => CONTROL_WIDTH_CLASS[props.width ?? 'auto']

  const items = (): readonly ActionMenuItem[] =>
    props.options.map((opt) => ({
      id: opt.value,
      label: opt.meta ? `${opt.label} (${opt.meta})` : opt.label,
      checked: opt.value === props.value,
      onSelect: () => props.onChange(opt.value),
    }))

  return (
    <ActionMenu
      items={items()}
      placement="bottom-start"
      minWidth={props.minMenuWidth ?? 160}
      trigger={
        <button
          type="button"
          title={labelText()}
          data-testid={props.testID}
          aria-label={props.accessibilityLabel}
          disabled={props.disabled}
          class={`inline-flex min-w-0 cursor-pointer items-center justify-between gap-2 rounded-[7px] border border-edge bg-raised px-2.5 text-title shadow-control transition-colors hover:bg-hover-raised disabled:cursor-default disabled:opacity-45 ${
            props.size === 'sm' ? 'h-7 text-[12px]' : 'h-8 text-[12.5px]'
          } ${widthCls()} ${props.class ?? ''}`}
        >
          <span class="min-w-0 flex-1 truncate text-left">{labelText()}</span>
          <Icon name="down" size={12} class="shrink-0 text-muted" />
        </button>
      }
    />
  )
}

// ── PopoverBox (Kobalte Popover) ─────────────────────────────────────────────

export interface PopoverBoxProps {
  readonly open?: boolean
  readonly onOpenChange?: (open: boolean) => void
  readonly placement?: 'top-start' | 'top-end' | 'bottom-start' | 'bottom-end'
  readonly width?: number
  readonly trigger: JSX.Element
  readonly children: JSX.Element
  readonly contentClass?: string
  readonly triggerClass?: string
}

export function PopoverBox(props: PopoverBoxProps): JSX.Element {
  return (
    <Popover
      open={props.open}
      onOpenChange={props.onOpenChange}
      placement={props.placement ?? 'bottom-start'}
      gutter={6}
    >
      <Popover.Trigger as="span" class={props.triggerClass ?? 'inline-flex'}>
        {props.trigger}
      </Popover.Trigger>
      <Popover.Portal>
        <Popover.Content
          style={props.width ? { width: `${props.width}px` } : undefined}
          class={`ui-pop-content z-50 rounded-[10px] border border-line bg-raised shadow-pop outline-none ${
            props.contentClass ?? 'p-2'
          }`}
        >
          {props.children}
        </Popover.Content>
      </Popover.Portal>
    </Popover>
  )
}

// ── ModalDialog (Kobalte Dialog) ─────────────────────────────────────────────

export interface ModalDialogProps {
  readonly open: boolean
  readonly onClose: () => void
  readonly title?: string
  readonly maxWidth?: number
  readonly busy?: boolean
  readonly testID?: string
  readonly headerExtra?: JSX.Element
  readonly footer?: JSX.Element
  readonly rawBody?: boolean
  readonly children?: JSX.Element
}

export function ModalDialog(props: ModalDialogProps): JSX.Element {
  return (
    <Dialog
      open={props.open}
      onOpenChange={(open) => {
        if (!open && !props.busy) props.onClose()
      }}
    >
      <Dialog.Portal>
        <Dialog.Overlay class="ui-dialog-overlay fixed inset-0 z-40 bg-scrim" />
        <div class="fixed inset-0 z-50 flex items-start justify-center overflow-y-auto px-4 pt-[72px] pb-8">
          <Dialog.Content
            data-testid={props.testID}
            style={{ 'max-width': `${props.maxWidth ?? 480}px` }}
            class="ui-dialog-content flex w-full flex-col overflow-hidden rounded-[12px] border border-line bg-raised shadow-pop outline-none"
          >
            <Show when={props.title}>
              {(title) => (
                <div class="flex h-12 shrink-0 items-center justify-between gap-2 border-b border-line pr-3 pl-4">
                  <Dialog.Title class="min-w-0 flex-1 truncate text-[15px] font-semibold text-title">
                    {title()}
                  </Dialog.Title>
                  {props.headerExtra}
                  <IconBtn
                    iconName="close"
                    size="sm"
                    surface="raised"
                    disabled={props.busy}
                    accessibilityLabel={bi('Close', '关闭')}
                    onPress={props.onClose}
                  />
                </div>
              )}
            </Show>

            <Show when={!props.rawBody} fallback={props.children}>
              <div class="flex flex-col gap-3.5 p-4">{props.children}</div>
            </Show>

            <Show when={props.footer}>
              <div class="flex shrink-0 items-center justify-end gap-2 border-t border-line px-4 py-2.5">
                {props.footer}
              </div>
            </Show>
          </Dialog.Content>
        </div>
      </Dialog.Portal>
    </Dialog>
  )
}

// ── Settings Layout Primitives ───────────────────────────────────────────────

export function SettingCard(props: {
  readonly title?: string
  readonly testID?: string
  readonly headerRight?: JSX.Element
  readonly children: JSX.Element
}): JSX.Element {
  return (
    <section data-testid={props.testID} class="flex flex-col gap-1.5">
      <Show when={props.title || props.headerRight}>
        <div class="flex items-center justify-between gap-2 px-0.5">
          <Show when={props.title}>
            {(t) => <h3 class="m-0 text-[12px] font-medium text-muted">{t()}</h3>}
          </Show>
          {props.headerRight}
        </div>
      </Show>
      <div class="rounded-[var(--ui-radius-card)] border border-line bg-paper px-3.5">
        {props.children}
      </div>
    </section>
  )
}

export function SettingRow(props: {
  readonly label: string
  readonly meta?: string
  readonly divider?: boolean
  readonly children?: JSX.Element
}): JSX.Element {
  return (
    <div
      class={`flex min-h-[42px] items-center justify-between gap-3 py-2 ${
        props.divider ? 'border-t border-line' : ''
      }`}
    >
      <div class="min-w-0 flex-1">
        <div class="truncate text-[13px] font-medium text-title">{props.label}</div>
        <Show when={props.meta}>
          {(m) => <div class="mt-0.5 truncate text-[11px] text-muted">{m()}</div>}
        </Show>
      </div>
      <div class="flex shrink-0 items-center gap-2">{props.children}</div>
    </div>
  )
}

export function ErrorAlert(props: { readonly message: string | null | undefined }): JSX.Element {
  return (
    <Show when={props.message}>
      {(msg) => (
        <div
          role="alert"
          class="rounded-[8px] bg-bad-bg px-3 py-2 text-[12px] font-medium leading-[1.45] text-bad"
        >
          {msg()}
        </div>
      )}
    </Show>
  )
}
