import React from 'react';

export interface IconButtonProps
  extends Omit<React.ButtonHTMLAttributes<HTMLButtonElement>, 'aria-label' | 'title'> {
  /** Required accessible name applied to aria-label (WCAG ARIA14 / SC 4.1.2). */
  label: string;
  /**
   * Optional tooltip text. Pass a string for a custom tooltip, `true` to mirror `label`,
   * or omit/`false` for no native title tooltip.
   */
  title?: string | boolean;
  /** Decorative icon element or glyph; automatically marked aria-hidden="true". */
  children: React.ReactNode;
}

/**
 * Shared icon button primitive enforcing both WCAG 2.2 SC 4.1.2 (required accessible
 * name via `label` + decorative icon `aria-hidden="true"`) and SC 2.5.8 (Target Size
 * Minimum via Technique C42 `min-w-6 min-h-6` = 24x24 CSS px).
 */
export const IconButton = React.forwardRef<HTMLButtonElement, IconButtonProps>(
  ({ label, title, type = 'button', className = '', children, ...rest }, ref) => {
    const resolvedTitle = title === true ? label : typeof title === 'string' ? title : undefined;

    const decorativeContent = React.isValidElement(children) ? (
      React.cloneElement(children as React.ReactElement<{ 'aria-hidden'?: boolean | 'true' | 'false' }>, {
        'aria-hidden': 'true',
      })
    ) : (
      <span aria-hidden="true">{children}</span>
    );

    return (
      <button
        ref={ref}
        type={type}
        aria-label={label}
        title={resolvedTitle}
        className={`inline-flex items-center justify-center min-w-6 min-h-6 shrink-0 ${className}`.trim()}
        {...rest}
      >
        {decorativeContent}
      </button>
    );
  }
);

IconButton.displayName = 'IconButton';
