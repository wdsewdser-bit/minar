import { Choices } from "../../components/Choices.tsx";
import { t } from "../../i18n/translate.ts";

/** Queue-or-steer switch, only while a run is active. */
export function DeliveryToggle(props: { value: "queue" | "steer"; onChange: (v: "queue" | "steer") => void }) {
  return (
    <Choices
      label={t("How to send while a turn runs")}
      class="segmented mini"
      options={["queue", "steer"]}
      value={props.value}
      onChange={props.onChange}
      attrs={(id) => ({
        title:
          id === "queue"
            ? t("Delivered after the tool that runs now")
            : t("Stops the output and is delivered at once, running tools go on in the background"),
      })}
    >
      {(id) => (id === "queue" ? t("Queue") : t("Interrupt"))}
    </Choices>
  );
}
