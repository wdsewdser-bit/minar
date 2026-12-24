import { For, Show } from "solid-js";
import { Fold } from "../../components/Fold.tsx";
import { Icon } from "../../components/Icon.tsx";
import { Evidence } from "./Evidence.tsx";
import { LongText } from "./LongText.tsx";
import { isClosedStatus, type LedgerCard, type LedgerRecord, recordLine } from "./ledgerView.ts";
import { NoteActionButtons, type NoteActions, PinButton, type PinControl } from "./NoteButtons.tsx";
import { Flags, StatusChip } from "./NoteMarks.tsx";

/** 决定与标记过的旧记录：不能只藏在历史里 / Older decisions and flagged records kept visible. */
function KeptRecord(props: { record: LedgerRecord; foldId: string; pin?: PinControl }) {
  return (
    <li class="lg-record">
      <LongText text={props.record.text || recordLine(props.record)} foldId={props.foldId} limit={120} />
      <div class="lg-meta">
        <Flags record={props.record} />
        <Evidence record={props.record} />
        <span class="spacer" />
        <PinButton record={props.record} pin={props.pin} />
      </div>
    </li>
  );
}

function HistoryEntry(props: { record: LedgerRecord; foldId: string; pin?: PinControl }) {
  return (
    <li>
      <Fold
        class="lg-entry"
        id={props.foldId}
        summary={
          <>
            <StatusChip status={props.record.status} />
            <span class="lg-line">{recordLine(props.record)}</span>
          </>
        }
      >
        <LongText text={props.record.text || props.record.content} foldId={props.foldId + ":text"} limit={600} />
        <Show when={props.record.entry?.next_step}>
          <p class="lg-entry-next">
            <b class="lg-label">下一步：</b>
            {props.record.entry?.next_step}
          </p>
        </Show>
        <div class="lg-meta">
          <Flags record={props.record} />
          <Evidence record={props.record} />
          <span class="spacer" />
          <PinButton record={props.record} pin={props.pin} />
        </div>
      </Fold>
    </li>
  );
}

const fileName = (path: string) => path.split(/[\\/]/).filter(Boolean).pop() ?? path;

export function LedgerTaskCard(props: {
  card: LedgerCard;
  foldKey: string;
  pin?: PinControl;
  noteActions?: NoteActions;
}) {
  const card = () => props.card;
  const entry = () => card().latest.entry;
  const nextStep = () => (isClosedStatus(card().status) ? "" : (entry()?.next_step ?? ""));
  const key = (suffix: string) => props.foldKey + ":" + suffix;
  return (
    <Fold
      class={"lg-task" + (card().status ? " st-" + card().status : "")}
      id={props.foldKey}
      initial={!isClosedStatus(card().status)}
      summary={
        <>
          <span class="chev" aria-hidden="true" />
          <span class="lg-head">
            <span class="lg-title">{card().title}</span>
            <span class="lg-sub">
              <StatusChip status={card().status} />
              <span class="lg-id mono">{card().id}</span>
              <Show when={card().history.length}>
                <span>{card().history.length + 1} 条记录</span>
              </Show>
              <Show when={card().latest.unverified}>
                <span class="lg-warn">
                  <Icon name="alert" size={12} />
                  证据未验证
                </span>
              </Show>
            </span>
          </span>
        </>
      }
    >
      <div class="lg-body">
        <Show when={card().latest.text}>
          <LongText text={card().latest.text} foldId={key("latest")} />
        </Show>
        <Show when={nextStep()}>
          <div class="lg-next">
            <b>下一步</b>
            <LongText text={nextStep()} foldId={key("next")} limit={160} />
          </div>
        </Show>
        <Show when={card().standing}>
          <Fold
            class="lg-standing"
            id={key("standing")}
            summary={
              <>
                <span class="chev" aria-hidden="true" />
                硬性约束（跨换窗永驻）
              </>
            }
          >
            <div class="lg-standing-body">
              <LongText text={card().standing!} foldId={key("standing:text")} limit={320} />
            </div>
          </Fold>
        </Show>
        <Show when={card().workStyle}>
          <Fold
            class="lg-workstyle"
            id={key("workstyle")}
            summary={
              <>
                <span class="chev" aria-hidden="true" />
                工作习惯与经验（跨换窗）
              </>
            }
          >
            <div class="lg-standing-body">
              <LongText text={card().workStyle!} foldId={key("workstyle:text")} limit={260} />
            </div>
          </Fold>
        </Show>
        <Show when={card().decisions.length}>
          <div class="lg-kept">
            <h5>此前的决定</h5>
            <ul>
              <For each={card().decisions}>
                {(record) => <KeptRecord record={record} foldId={key("kept:" + record.seq)} pin={props.pin} />}
              </For>
            </ul>
          </div>
        </Show>
        <Show when={card().flagged.length}>
          <div class="lg-kept">
            <h5>已钉住或待核实</h5>
            <ul>
              <For each={card().flagged}>
                {(record) => <KeptRecord record={record} foldId={key("kept:" + record.seq)} pin={props.pin} />}
              </For>
            </ul>
          </div>
        </Show>
        <Show when={entry()?.anchors.length}>
          <div class="lg-anchors">
            <span class="lg-k">定位</span>
            <For each={entry()!.anchors}>
              {(anchor) => (
                <span
                  class="cs-anchor"
                  title={[anchor.path, anchor.note, anchor.text ?? anchor.match].filter(Boolean).join("\n")}
                >
                  {fileName(anchor.path)}
                </span>
              )}
            </For>
          </div>
        </Show>
        <div class="lg-meta">
          <Evidence record={card().latest} />
          <Show when={card().latest.pinned}>
            <span class="lg-pinned">
              <Icon name="pin" size={12} />
              已钉住
            </span>
          </Show>
          <span class="spacer" />
          <PinButton record={card().latest} pin={props.pin} />
          <NoteActionButtons record={card().latest} actions={props.noteActions} />
        </div>
        <Show when={card().history.length}>
          <Fold class="lg-history" id={key("history")} summary={<>历史 {card().history.length} 条</>}>
            <ol>
              <For each={card().history}>
                {(record) => <HistoryEntry record={record} foldId={key("entry:" + record.seq)} pin={props.pin} />}
              </For>
            </ol>
          </Fold>
        </Show>
      </div>
    </Fold>
  );
}
