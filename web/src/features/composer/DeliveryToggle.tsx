import { Choices } from "../../components/Choices.tsx";

/** 回合运行中才出现：排队 / 插话 / Queue-or-steer switch, only while a run is active. */
export function DeliveryToggle(props: { value: "queue" | "steer"; onChange: (v: "queue" | "steer") => void }) {
  return (
    <Choices
      label="运行中发送方式"
      class="segmented mini"
      options={["queue", "steer"]}
      value={props.value}
      onChange={props.onChange}
      attrs={(id) => ({
        title: id === "queue" ? "等当前工具结束后送达" : "打断当前输出立即送达，运行中的工具转入后台",
      })}
    >
      {(id) => (id === "queue" ? "排队" : "插话")}
    </Choices>
  );
}
