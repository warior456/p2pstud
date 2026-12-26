import React from 'react';

export interface ProgressBarProps {
  /** Current numeric progress value. Clamped between min and max. Omit (or set indeterminate) when progress is unknown. */
  value?: number;
  /** Render an indeterminate animated track and omit aria-valuenow. */
  indeterminate?: boolean;
  /** Minimum progress value. Defaults to 0. */
  min?: number;
  /** Maximum progress value. Defaults to 100. */
  max?: number;
  /** Accessible name for the progressbar (aria-label). */
  label?: string;
  /** ID of an element labelling the progressbar (aria-labelledby). */
  labelledBy?: string;
  /** Optional human-readable text alternative for the current value (aria-valuetext). */
  valueText?: string;
  /** Tailwind classes for the outer progress track. */
  className?: string;
  /** Tailwind classes for the inner progress fill indicator. */
  indicatorClassName?: string;
  /** Optional visual width percentage override (e.g. 100% on error state). */
  fillWidthPercent?: number;
}

export const ProgressBar: React.FC<ProgressBarProps> = ({
  value,
  indeterminate = false,
  min = 0,
  max = 100,
  label,
  labelledBy,
  valueText,
  className = 'w-full bg-gray-200 rounded-full h-1.5 overflow-hidden',
  indicatorClassName = 'bg-blue-600 h-full rounded-full transition-all duration-150',
  fillWidthPercent,
}) => {
  const isIndeterminate = indeterminate || value === undefined;
  const safeMin = Number.isFinite(min) ? min : 0;
  const safeMax = Number.isFinite(max) && max > safeMin ? max : safeMin + 100;
  const clamped = Math.min(
    safeMax,
    Math.max(safeMin, value !== undefined && Number.isFinite(value) ? value : safeMin)
  );
  const roundedValue = Math.round(clamped);
  const computedPercent = ((clamped - safeMin) / (safeMax - safeMin)) * 100;
  const widthPercent =
    fillWidthPercent !== undefined
      ? Math.min(100, Math.max(0, fillWidthPercent))
      : Math.min(100, Math.max(0, computedPercent));

  return (
    <div
      role="progressbar"
      aria-valuemin={isIndeterminate ? undefined : safeMin}
      aria-valuemax={isIndeterminate ? undefined : safeMax}
      aria-valuenow={isIndeterminate ? undefined : roundedValue}
      aria-label={label}
      aria-labelledby={labelledBy}
      aria-valuetext={valueText}
      className={className}
    >
      <div
        className={
          isIndeterminate
            ? `${indicatorClassName} animate-indeterminate motion-reduce:animate-none`
            : indicatorClassName
        }
        style={isIndeterminate ? undefined : { width: `${widthPercent}%` }}
      />
    </div>
  );
};
