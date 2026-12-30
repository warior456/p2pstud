import React, { useMemo, useRef, useState } from 'react';
import * as DropdownMenu from '@radix-ui/react-dropdown-menu';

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
  onSelect: (e: React.MouseEvent<HTMLElement> | Event) => void;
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
  items?: ActionMenuEntry[];
  /** Optional lazy builder invoked only while the menu is open (avoids per-row menu allocation). */
  getItems?: () => ActionMenuEntry[];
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
  getItems,
  triggerLabel,
  triggerTitle,
  triggerIcon,
  triggerClassName = 'p-1 rounded hover:bg-gray-200 text-fg-icon hover:text-gray-600 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 focus-visible:ring-offset-1',
  menuLabel,
  menuClassName = 'bg-white border border-gray-200 shadow-lg rounded-lg py-1 z-50 text-xs w-60 font-normal',
  open: controlledOpen,
  onOpenChange,
}) => {
  const [uncontrolledOpen, setUncontrolledOpen] = useState(false);
  const isControlled = controlledOpen !== undefined;
  const isOpen = isControlled ? controlledOpen : uncontrolledOpen;
  const triggerRef = useRef<HTMLButtonElement>(null);
  const openedByPointerDownRef = useRef(false);
  const openedByKeyDownRef = useRef(false);
  const skipNextRestoreFocusRef = useRef(false);

  const setOpen = (nextOpen: boolean) => {
    if (!isControlled) {
      setUncontrolledOpen(nextOpen);
    }
    onOpenChange?.(nextOpen);
  };

  // Lazy-evaluate menu entries ONLY when open (Wave 3.4 optimization).
  const resolvedItems = useMemo<ActionMenuEntry[]>(() => {
    if (!isOpen) return [];
    if (getItems) return getItems();
    return items ?? [];
  }, [isOpen, getItems, items]);

  return (
    <DropdownMenu.Root
      open={isOpen}
      onOpenChange={setOpen}
      modal={false}
    >
      <div className="inline-flex items-center">
        <DropdownMenu.Trigger asChild>
          <button
            ref={triggerRef}
            type="button"
            aria-label={triggerLabel}
            title={triggerTitle ?? triggerLabel}
            onPointerDown={(e) => {
              e.stopPropagation();
              if (e.button === 0 && !e.ctrlKey) {
                openedByPointerDownRef.current = true;
              }
            }}
            onKeyDown={(e) => {
              if (e.key === 'ArrowDown' || e.key === 'ArrowUp' || e.key === 'Enter' || e.key === ' ') {
                e.stopPropagation();
                openedByKeyDownRef.current = true;
              } else if (e.key === 'Escape' && isOpen) {
                e.stopPropagation();
              }
            }}
            onClick={(e) => {
              e.stopPropagation();
              // Support synthetic fireEvent.click (which doesn't dispatch pointerdown) without
              // double-toggling real pointer or keyboard interactions handled by Radix.
              if (openedByPointerDownRef.current || openedByKeyDownRef.current) {
                openedByPointerDownRef.current = false;
                openedByKeyDownRef.current = false;
                return;
              }
              setOpen(!isOpen);
            }}
            className={triggerClassName}
          >
            {triggerIcon}
          </button>
        </DropdownMenu.Trigger>

        {isOpen && (
          <DropdownMenu.Portal>
            <DropdownMenu.Content
              align="end"
              sideOffset={4}
              collisionPadding={8}
              loop
              aria-label={menuLabel ?? triggerLabel}
              onClick={(e) => e.stopPropagation()}
              onCloseAutoFocus={(event) => {
                if (skipNextRestoreFocusRef.current) {
                  skipNextRestoreFocusRef.current = false;
                  event.preventDefault();
                  return;
                }
                if (
                  typeof document !== 'undefined' &&
                  document.querySelector('[aria-modal="true"]')
                ) {
                  event.preventDefault();
                  return;
                }
                if (triggerRef.current?.isConnected) {
                  event.preventDefault();
                  triggerRef.current.focus();
                }
              }}
              onKeyDown={(e) => {
                if (e.key === 'Tab') {
                  // Close menu without trapping focus (WCAG 2.1.2)
                  setOpen(false);
                }
              }}
              className={menuClassName}
            >
              {resolvedItems.map((entry) => {
                if (isSeparator(entry)) {
                  return (
                    <DropdownMenu.Separator
                      key={entry.id}
                      className="border-t border-gray-100 my-1"
                    />
                  );
                }

                return (
                  <DropdownMenu.Item
                    key={entry.id}
                    disabled={entry.disabled}
                    textValue={entry.label}
                    title={entry.title}
                    onSelect={(event) => {
                      if (entry.disabled) {
                        event.preventDefault();
                        return;
                      }
                      if (entry.keepOpen) {
                        event.preventDefault();
                      } else if (entry.restoreFocus === false) {
                        skipNextRestoreFocusRef.current = true;
                      }
                      entry.onSelect(event);
                    }}
                    className={`w-full text-left px-3 py-1.5 flex items-center gap-2 outline-none cursor-pointer data-[highlighted]:bg-blue-50 data-[highlighted]:ring-2 data-[highlighted]:ring-inset data-[highlighted]:ring-blue-500 data-[disabled]:opacity-50 data-[disabled]:cursor-not-allowed ${
                      entry.className ?? 'hover:bg-gray-100 text-gray-700'
                    }`}
                  >
                    {entry.icon}
                    <span>{entry.label}</span>
                    {entry.badge}
                  </DropdownMenu.Item>
                );
              })}
            </DropdownMenu.Content>
          </DropdownMenu.Portal>
        )}
      </div>
    </DropdownMenu.Root>
  );
};
