import React, { useEffect, useLayoutEffect, useRef } from 'react';

const FOCUSABLE_SELECTOR = [
  'a[href]',
  'area[href]',
  'button:not([disabled])',
  'input:not([disabled]):not([type="hidden"])',
  'select:not([disabled])',
  'textarea:not([disabled])',
  '[tabindex]:not([tabindex="-1"])',
].join(', ');

function getFocusableElements(container: HTMLElement): HTMLElement[] {
  return Array.from(container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)).filter(
    (el) => !el.hasAttribute('hidden') && el.getAttribute('aria-hidden') !== 'true'
  );
}

export interface ModalDialogProps {
  isOpen: boolean;
  onClose?: () => void;
  titleId: string;
  descriptionId?: string;
  role?: 'dialog' | 'alertdialog';
  dismissible?: boolean;
  initialFocusRef?: React.RefObject<HTMLElement | null>;
  className?: string;
  backdropClassName?: string;
  children: React.ReactNode;
}

export const ModalDialog: React.FC<ModalDialogProps> = ({
  isOpen,
  onClose,
  titleId,
  descriptionId,
  role = 'dialog',
  dismissible = true,
  initialFocusRef,
  className = '',
  backdropClassName = 'backdrop:bg-black/50 backdrop:backdrop-blur-sm',
  children,
}) => {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const previousFocusRef = useRef<HTMLElement | null>(null);
  const wasOpenRef = useRef<boolean>(false);
  const onCloseRef = useRef(onClose);
  const dismissibleRef = useRef(dismissible);
  const initialFocusRefHolder = useRef(initialFocusRef);
  const isProgrammaticCloseRef = useRef(false);

  onCloseRef.current = onClose;
  dismissibleRef.current = dismissible;
  initialFocusRefHolder.current = initialFocusRef;

  // Capture the trigger element before DOM commit so child autoFocus cannot overwrite it.
  if (isOpen && !wasOpenRef.current && typeof document !== 'undefined') {
    const active = document.activeElement;
    if (active instanceof HTMLElement) {
      previousFocusRef.current = active;
    }
  }

  useLayoutEffect(() => {
    const dialog = dialogRef.current;
    if (!isOpen || !dialog) {
      wasOpenRef.current = false;
      return;
    }

    wasOpenRef.current = true;
    isProgrammaticCloseRef.current = false;

    if (!dialog.open) {
      dialog.showModal();
    }

    const initialTarget = initialFocusRefHolder.current?.current;
    if (initialTarget && typeof initialTarget.focus === 'function') {
      initialTarget.focus();
    } else {
      dialog.focus();
    }

    return () => {
      if (dialog.open) {
        isProgrammaticCloseRef.current = true;
        dialog.close();
      }
      const previousFocus = previousFocusRef.current;
      if (previousFocus && previousFocus.isConnected && typeof previousFocus.focus === 'function') {
        previousFocus.focus();
      }
    };
  }, [isOpen]);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (!isOpen || !dialog) return;

    const handleCancel = (event: Event) => {
      // Keep React state as the single source of truth for closing.
      event.preventDefault();
      if (dismissibleRef.current) {
        onCloseRef.current?.();
      }
    };

    const handleClose = () => {
      if (isProgrammaticCloseRef.current) {
        isProgrammaticCloseRef.current = false;
        return;
      }
      // Handle Chromium/WebView2 CloseWatcher double-Escape abuse prevention, which
      // can close <dialog> without firing `cancel`.
      if (!dismissibleRef.current) {
        if (!dialog.open) {
          dialog.showModal();
        }
      } else {
        onCloseRef.current?.();
      }
    };

    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Tab') {
        // Prevent non-Tab keys (including Escape and viewer shortcuts) from bubbling
        // out of the modal to background window keydown listeners.
        event.stopPropagation();
        return;
      }

      const focusable = getFocusableElements(dialog);
      if (focusable.length === 0) {
        event.preventDefault();
        dialog.focus();
        return;
      }

      const first = focusable[0];
      const last = focusable[focusable.length - 1];
      const active = document.activeElement;

      if (event.shiftKey) {
        if (active === first || active === dialog || !dialog.contains(active)) {
          event.preventDefault();
          last.focus();
        }
      } else {
        if (active === last || !dialog.contains(active)) {
          event.preventDefault();
          first.focus();
        }
      }
    };

    dialog.addEventListener('cancel', handleCancel);
    dialog.addEventListener('close', handleClose);
    dialog.addEventListener('keydown', handleKeyDown);

    return () => {
      dialog.removeEventListener('cancel', handleCancel);
      dialog.removeEventListener('close', handleClose);
      dialog.removeEventListener('keydown', handleKeyDown);
    };
  }, [isOpen]);

  if (!isOpen) return null;

  return (
    <dialog
      ref={dialogRef}
      role={role === 'alertdialog' ? 'alertdialog' : undefined}
      aria-modal="true"
      aria-labelledby={titleId}
      aria-describedby={descriptionId}
      tabIndex={-1}
      className={`p-0 m-auto bg-transparent border-0 max-h-[calc(100vh-2rem)] overflow-visible focus:outline-none w-[calc(100%-2rem)] ${backdropClassName} ${className}`.trim()}
    >
      {children}
    </dialog>
  );
};
