import React from 'react';

export type StatusBannerUrgency = 'polite' | 'assertive';

export interface StatusBannerProps extends React.HTMLAttributes<HTMLElement> {
  /**
   * 'polite' renders role="status" with aria-live="polite" (WCAG ARIA22).
   * 'assertive' renders role="alert" with aria-live="assertive" (WCAG ARIA19).
   */
  urgency?: StatusBannerUrgency;
  /** Sets aria-atomic on the live region. Defaults to true. */
  atomic?: boolean;
  /** Underlying HTML element tag. Defaults to 'div'. */
  as?: 'div' | 'span' | 'p';
  /** Controls whether the banner content is visible. Defaults to true. */
  visible?: boolean;
  /**
   * When true and visible is false, keeps the live-region node mounted in the DOM
   * (visually hidden via sr-only) so WebViews reliably announce injected messages.
   */
  keepMounted?: boolean;
  children?: React.ReactNode;
}

export const StatusBanner: React.FC<StatusBannerProps> = ({
  urgency = 'polite',
  atomic = true,
  as = 'div',
  visible = true,
  keepMounted = false,
  className,
  children,
  ...rest
}) => {
  if (!visible && !keepMounted) {
    return null;
  }

  const role = urgency === 'assertive' ? 'alert' : 'status';
  const ariaLive = urgency === 'assertive' ? 'assertive' : 'polite';
  const Tag = as;

  return (
    <Tag
      role={role}
      aria-live={ariaLive}
      aria-atomic={atomic}
      className={visible ? className : 'sr-only'}
      {...rest}
    >
      {visible ? children : null}
    </Tag>
  );
};
