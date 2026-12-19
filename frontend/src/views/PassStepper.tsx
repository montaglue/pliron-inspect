type PassStepperProps = {
  /** The shown snapshot. */
  step: number;
  /** How many snapshots the trace has. */
  count: number;
  onStep: (step: number) => void;
};

/** The snapshot before and after the shown one, as in the Text view. */
export function PassStepper({ step, count, onStep }: PassStepperProps) {
  return (
    <div className="diff-toolbar-actions">
      <button type="button" onClick={() => onStep(step - 1)} disabled={step <= 0} title="The IR before this pass">
        Prev
      </button>
      <button
        type="button"
        onClick={() => onStep(step + 1)}
        disabled={step >= count - 1}
        title="The IR after the next pass"
      >
        Next
      </button>
    </div>
  );
}
