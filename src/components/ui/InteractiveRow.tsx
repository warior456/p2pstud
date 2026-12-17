import React from 'react';

const INTERACTIVE_SELECTOR =
  'button, a[href], input, select, textarea, [role="menu"], [role="menuitem"]';

export interface InteractiveRowProps
  extends Omit<
    React.HTMLAttributes<HTMLDivElement>,
    'onClick' | 'onContextMenu' | 'onKeyDown'
  > {
  onActivate?: () => void;
  onOpenContextMenu?: () => void;
  children: React.ReactNode;
}

export const InteractiveRow: React.FC<InteractiveRowProps> = ({
  onActivate,
  onOpenContextMenu,
  className = '',
  children,
  ...rest
}) => {
  const handleRowClick = (e: React.MouseEvent<HTMLDivElement>) => {
    const target = e.target as HTMLElement | null;
    if (target?.closest(INTERACTIVE_SELECTOR)) {
      return;
    }
    onActivate?.();
  };

  const handleContextMenu = (e: React.MouseEvent<HTMLDivElement>) => {
    if (!onOpenContextMenu) return;
    e.preventDefault();
    onOpenContextMenu();
  };

  const handleKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    if (!onOpenContextMenu) return;
    if ((e.shiftKey && e.key === 'F10') || e.key === 'ContextMenu') {
      e.preventDefault();
      e.stopPropagation();
      onOpenContextMenu();
    }
  };

  return (
    <div
      {...rest}
      onClick={handleRowClick}
      onContextMenu={handleContextMenu}
      onKeyDown={handleKeyDown}
      className={className}
    >
      {children}
    </div>
  );
};

export interface InteractiveRowPrimaryButtonProps
  extends React.ButtonHTMLAttributes<HTMLButtonElement> {
  children: React.ReactNode;
}

export const InteractiveRowPrimaryButton: React.FC<InteractiveRowPrimaryButtonProps> = ({
  className = '',
  onClick,
  children,
  ...rest
}) => {
  return (
    <button
      {...rest}
      type="button"
      onClick={(e) => {
        e.stopPropagation();
        onClick?.(e);
      }}
      className={`text-left rounded px-1 -mx-1 py-0.5 cursor-pointer focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 focus-visible:ring-inset ${className}`}
    >
      {children}
    </button>
  );
};
