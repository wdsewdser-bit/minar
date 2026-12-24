/**
 * The area around a layer: a click on it closes the layer. That is a shortcut for the pointer only, so it is hidden from
 * everybody who has Escape and the buttons of the layer instead.
 * It lies behind the layer and not around it: a press that starts inside the layer and ends out here is no click on it.
 */
export function Backdrop(props: { class?: string; onClose: () => void }) {
  return <div class={`backdrop ${props.class ?? ""}`} aria-hidden="true" onClick={() => props.onClose()} />;
}
