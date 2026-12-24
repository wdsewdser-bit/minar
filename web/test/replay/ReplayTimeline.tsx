import { MessageList } from "../../src/features/timeline/MessageList.tsx";
import type { SessionView } from "../../src/types.ts";

export function ReplayTimeline(props: { session: SessionView }) {
  const noop = () => {};
  return (
    <div class="chat-area">
      <div class="chat-col">
        <div class="messages-scroll">
          <div class="timeline-content col">
            <MessageList
              session={props.session}
              live={Object.values(props.session.liveBlocks)}
              waiting={null}
              noProvider={false}
              unsupported={() => true}
              onConfigure={noop}
              onPin={noop}
              onRevert={noop}
              onLoadFull={noop}
              onSkipPrefetch={async () => undefined}
              onFeedback={noop}
            />
          </div>
        </div>
      </div>
    </div>
  );
}
