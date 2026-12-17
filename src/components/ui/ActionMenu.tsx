import React, { useEffect, useId, useRef, useState } from 'react';

export interface ActionMenuItem {
  id: string;
  label: string;
  icon?: React.ReactNode;
  badge?: React.ReactNode;
  title?: string;
  className?: string;
  disabled?: boolean;
  keepOpen?: boolean;
  restoreFocus?: boolean;
  onSelect: (e: React.MouseEvent<HTMLButtonElement>) => void;
}

export interface ActionMenuSeparator {
  id: string;
  type: 'separator';
}

export type ActionMenuEntry = ActionMenuItem | ActionMenuSeparator;

function isSeparator(entry: ActionMenuEntry): entry is ActionMenuSeparator {
  return 'type' in entry && entry.type === 'separator';
}

export interface ActionMenuProps {
  items: ActionMenuEntry[];
  triggerLabel: string;
  triggerTitle?: string;
  triggerIcon: React.ReactNode;
  triggerClassName?: string;
  menuLabel?: string;
  menuClassName?: string;
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
}

export const ActionMenu: React.FC<ActionMenuProps> = ({
  items,
  triggerLabel,
  triggerTitle,
  triggerIcon,
  triggerClassName = 'p-1 rounded hover:bg-gray-200 text-gray-400 hover:text-gray-600 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 focus-visible:ring-offset-1',
  menuLabel,
  menuClassName = 'absolute right-4 top-10 bg-white border border-gray-200 shadow-lg rounded-lg py-1 z-20 text-xs w-60 font-normal',
  open: controlledOpen,
  onOpenChange,
}) => {
  const [uncontrolledOpen, setUncontrolledOpen] = useState(false);
  const isControlled = controlledOpen !== undefined;
  const isOpen = isControlled ? controlledOpen : uncontrolledOpen;

  const menuId = useId();
  const containerRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const pendingFocusEdgeRef = useRef<'first' | 'last'>('first');

  const setOpen = (nextOpen: boolean) => {
    if (!isControlled) {
      setUncontrolledOpen(nextOpen);
    }
    onOpenChange?.(nextOpen);
  };

  const getEnabledMenuItems = (): HTMLButtonElement[] => {
    if (!menuRef.current) return [];
    return Array.from(
      menuRef.current.querySelectorAll<HTMLButtonElement>(
        'button[role="menuitem"]:not(:disabled)'
      )
    );
  };

  const focusMenuItemAt = (index: number) => {
    const enabled = getEnabledMenuItems();
    if (enabled.length === 0) return;
    const wrappedIndex = ((index % enabled.length) + enabled.length) % enabled.length;
    enabled[wrappedIndex]?.focus();
  };

  // Move focus into the menu when it opens
  useEffect(() => {
    if (!isOpen) return;
    const enabled = getEnabledMenuItems();
    if (enabled.length === 0) return;

    if (pendingFocusEdgeRef.current === 'last') {
      enabled[enabled.length - 1]?.focus();
    } else {
      enabled[0]?.focus();
    }
    pendingFocusEdgeRef.current = 'first';
  }, [isOpen]);

  // Dismiss on outside pointer click instead of onMouseLeave
  useEffect(() => {
    if (!isOpen) return;

    const handlePointerDown = (event: MouseEvent) => {
      const target = event.target as Node | null;
      if (!target) return;
      if (containerRef.current?.contains(target)) return;

      setOpen(false);

      const isTargetFocusable =
        target instanceof HTMLElement &&
        Boolean(
          target.closest(
            'button, a[href], input, select, textarea, [tabindex]:not([tabindex="-1"])'
          )
        );

      if (!isTargetFocusable && triggerRef.current?.isConnected) {
        event.preventDefault();
        triggerRef.current.focus();
      }
    };

    document.addEventListener('mousedown', handlePointerDown);
    return () => {
      document.removeEventListener('mousedown', handlePointerDown);
    };
  }, [isOpen]);

  const handleTriggerClick = (e: React.MouseEvent<HTMLButtonElement>) => {
    e.stopPropagation();
    pendingFocusEdgeRef.current = 'first';
    setOpen(!isOpen);
  };

  const handleTriggerKeyDown = (e: React.KeyboardEvent<HTMLButtonElement>) => {
    if (e.key === 'ArrowDown') {
      e.preventDefault();
      e.stopPropagation();
      pendingFocusEdgeRef.current = 'first';
      setOpen(true);
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      e.stopPropagation();
      pendingFocusEdgeRef.current = 'last';
      setOpen(true);
    } else if (e.key === 'Escape' && isOpen) {
      e.preventDefault();
      e.stopPropagation();
      setOpen(false);
    }
  };

  const handleMenuKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    const enabled = getEnabledMenuItems();
    const activeIndex = enabled.findIndex((el) => el === document.activeElement);

    switch (e.key) {
      case 'ArrowDown':
        e.preventDefault();
        e.stopPropagation();
        focusMenuItemAt(activeIndex === -1 ? 0 : activeIndex + 1);
        break;
      case 'ArrowUp':
        e.preventDefault();
        e.stopPropagation();
        focusMenuItemAt(activeIndex === -1 ? enabled.length - 1 : activeIndex - 1);
        break;
      case 'Home':
        e.preventDefault();
        e.stopPropagation();
        focusMenuItemAt(0);
        break;
      case 'End':
        e.preventDefault();
        e.stopPropagation();
        focusMenuItemAt(enabled.length - 1);
        break;
      case 'Escape':
        e.preventDefault();
        e.stopPropagation();
        setOpen(false);
        triggerRef.current?.focus();
        break;
      case 'Tab':
        // Close menu without trapping focus (WCAG 2.1.2)
        setOpen(false);
        break;
    }
  };

  return (
    <div ref={containerRef} className="inline-flex items-center">
      <button
        ref={triggerRef}
        type="button"
        aria-haspopup="menu"
        aria-expanded={isOpen}
        aria-controls={menuId}
        aria-label={triggerLabel}
        title={triggerTitle ?? triggerLabel}
        onClick={handleTriggerClick}
        onKeyDown={handleTriggerKeyDown}
        className={triggerClassName}
      >
        {triggerIcon}
      </button>

      {isOpen && (
        <div
          ref={menuRef}
          id={menuId}
          role="menu"
          aria-label={menuLabel ?? triggerLabel}
          onKeyDown={handleMenuKeyDown}
          onClick={(e) => e.stopPropagation()}
          className={menuClassName}
        >
          {items.map((entry) => {
            if (isSeparator(entry)) {
              return (
                <div
                  key={entry.id}
                  role="separator"
                  className="border-t border-gray-100 my-1"
                />
              );
            }

            return (
              <button
                key={entry.id}
                type="button"
                role="menuitem"
                tabIndex={-1}
                disabled={entry.disabled}
                title={entry.title}
                onClick={(e) => {
                  e.stopPropagation();
                  if (entry.disabled) return;
                  if (!entry.keepOpen) {
                    setOpen(false);
                  }
                  entry.onSelect(e);
                  if (
                    !entry.keepOpen &&
                    entry.restoreFocus !== false &&
                    triggerRef.current?.isConnected
                  ) {
                    triggerRef.current.focus();
                  }
                }}
                className={`w-full text-left px-3 py-1.5 flex items-center gap-2 focus-visible:outline-none focus-visible:bg-blue-50 focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-blue-500 disabled:opacity-50 disabled:cursor-not-allowed ${
                  entry.className ?? 'hover:bg-gray-100 text-gray-700'
                }`}
              >
                {entry.icon}
                <span>{entry.label}</span>
                {entry.badge}
              </button>
            );
          })}
        </div>
      )}
    </div>
  );
};
