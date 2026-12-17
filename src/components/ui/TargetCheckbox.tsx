import React from 'react';

export interface TargetCheckboxProps
  extends Omit<React.InputHTMLAttributes<HTMLInputElement>, 'type'> {
  /** Additional classes for the wrapping 24x24 CSS px <label> hit area. */
  wrapperClassName?: string;
  /** Optional inline label content rendered alongside the native checkbox. */
  children?: React.ReactNode;
  /** Stops click event propagation on the wrapping <label> (e.g. inside clickable rows). */
  stopPropagation?: boolean;
}

/**
 * Shared checkbox wrapper enforcing WCAG 2.2 SC 2.5.8 (Target Size Minimum)
 * via a centered 24x24 CSS px (`min-w-6 min-h-6`) <label> hit area around a
 * native <input type="checkbox">.
 */
export const TargetCheckbox = React.forwardRef<HTMLInputElement, TargetCheckboxProps>(
  (
    {
      className = '',
      wrapperClassName = '',
      children,
      stopPropagation = false,
      ...props
    },
    ref
  ) => {
    return (
      <label
        onClick={stopPropagation ? (e) => e.stopPropagation() : undefined}
        className={`inline-flex items-center justify-center min-w-6 min-h-6 cursor-pointer shrink-0 ${wrapperClassName}`.trim()}
      >
        <input
          ref={ref}
          type="checkbox"
          className={`cursor-pointer ${className}`.trim()}
          {...props}
        />
        {children}
      </label>
    );
  }
);

TargetCheckbox.displayName = 'TargetCheckbox';
