import { t } from "../../i18n/translate.ts";
import { ChatImageThumbs } from "../attachments/ChatImageThumbs.tsx";
import { plainLine } from "./toolText.ts";

/** Report line with an optional thumbnail grid that opens the lightbox. */
export function ReportLine(props: { text: string; images?: unknown }) {
  return (
    <div class="flow-report-wrap">
      <p class="flow-report" role="status">
        <span class="flow-report-dot" aria-hidden="true" />
        <span>{plainLine(props.text) || t("Progress report")}</span>
      </p>
      <ChatImageThumbs name={() => t("Progress report")} images={props.images} grid />
    </div>
  );
}
