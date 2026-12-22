// Mono, tabular value that counts up to `value` and formats on the fly.
// Component-only module (react-refresh); the motion hooks it builds on live
// in ./animated.

import { useAnimatedNumber } from "@/components/animated";

export function AnimatedNumber(props: {
  value: number;
  format: (n: number) => string;
  className?: string;
}) {
  const shown = useAnimatedNumber(props.value);
  return (
    <span className={`font-mono tabular-nums ${props.className ?? ""}`}>
      {props.format(shown)}
    </span>
  );
}
