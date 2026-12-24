import { ChatImageThumbs } from "../attachments/ChatImageThumbs.tsx";

/** 进度汇报行；有附图时在下方按网格显示缩略图，点击开灯箱 / Report line with an optional thumbnail grid that opens the lightbox. */
export function ReportLine(props: { text: string; images?: unknown }) {
  return (
    <div class="flow-report-wrap">
      <p class="flow-report" role="status">
        <span class="flow-report-dot" aria-hidden="true" />
        <span>{props.text || "进度汇报"}</span>
      </p>
      <ChatImageThumbs name={() => "进度汇报"} images={props.images} grid />
    </div>
  );
}
