const colors = ["#0f766e", "#a34c0b", "#6351bc", "#245cb7", "#a33c77", "#527115", "#a33f46", "#466482"];

/** Stable across sessions, themes and surfaces; the white initial contrasts with every swatch. */
export function agentAvatarColor(name: string): string {
  let hash = 2166136261;
  for (const character of name) hash = Math.imul(hash ^ character.codePointAt(0)!, 16777619);
  return colors[(hash >>> 0) % colors.length];
}

export function AgentAvatar(props: { name: string; size?: number }) {
  const initial = () => {
    const [character = "·"] = props.name.trim();
    const [uppercase] = character.toUpperCase();
    return uppercase;
  };
  return (
    <span
      class="agent-avatar"
      aria-hidden="true"
      style={{
        "--agent-avatar-size": props.size === undefined ? undefined : props.size + "px",
        "background-color": agentAvatarColor(props.name),
      }}
    >
      {initial()}
    </span>
  );
}
