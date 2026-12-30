import React, { useRef } from 'react';
import * as Dialog from '@radix-ui/react-dialog';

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

function normalizeOverlayClasses(backdropClassName: string): string {
  return backdropClassName.replace(/\bbackdrop:/g, '').trim();
}

function isInsideSonnerToast(target: EventTarget | null): boolean {
  if (!target || typeof target !== 'object') return false;
  const el =
    'closest' in target && typeof (target as Element).closest === 'function'
      ? (target as Element)
      : 'parentElement' in target
        ? (target as Node).parentElement
        : null;
  return Boolean(el?.closest('[data-sonner-toast], [data-sonner-toaster]'));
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
  backdropClassName = 'bg-black/50 backdrop-blur-sm',
  children,
}) => {
  const triggerBeforeOpenRef = useRef<HTMLElement | null>(null);
  const wasOpenRef = useRef<boolean>(false);

  // Capture trigger element synchronously before Radix mounts the portal
  // so focus is restored reliably even when ModalDialog is conditionally mounted.
  if (isOpen && !wasOpenRef.current && typeof document !== 'undefined') {
    const active = document.activeElement;
    if (active instanceof HTMLElement && active !== document.body) {
      triggerBeforeOpenRef.current = active;
    }
    wasOpenRef.current = true;
  } else if (!isOpen && wasOpenRef.current) {
    wasOpenRef.current = false;
  }

  const overlayClasses = normalizeOverlayClasses(backdropClassName);

  const handleOpenChange = (nextOpen: boolean) => {
    if (!nextOpen && dismissible) {
      onClose?.();
    }
  };

  return (
    <Dialog.Root open={isOpen} onOpenChange={handleOpenChange} modal>
      <Dialog.Portal>
        <Dialog.Overlay
          className={`fixed inset-0 z-50 ${overlayClasses}`}
        />
        <Dialog.Content
          role={role}
          aria-modal="true"
          aria-labelledby={titleId}
          aria-describedby={descriptionId}
          onOpenAutoFocus={(event) => {
            const target = initialFocusRef?.current;
            if (target && typeof target.focus === 'function') {
              event.preventDefault();
              target.focus();
            }
          }}
          onCloseAutoFocus={(event) => {
            const prev = triggerBeforeOpenRef.current;
            if (prev && prev.isConnected && typeof prev.focus === 'function') {
              event.preventDefault();
              prev.focus();
            }
          }}
          onEscapeKeyDown={(event) => {
            event.stopPropagation();
            if (!dismissible) {
              event.preventDefault();
            }
          }}
          onPointerDownOutside={(event) => {
            const originalTarget = (event as CustomEvent<{ originalEvent?: Event }>).detail
              ?.originalEvent?.target ?? null;
            if (
              !dismissible ||
              isInsideSonnerToast(event.target) ||
              isInsideSonnerToast(originalTarget)
            ) {
              event.preventDefault();
            }
          }}
          onInteractOutside={(event) => {
            const originalTarget = (event as CustomEvent<{ originalEvent?: Event }>).detail
              ?.originalEvent?.target ?? null;
            if (
              !dismissible ||
              isInsideSonnerToast(event.target) ||
              isInsideSonnerToast(originalTarget)
            ) {
              event.preventDefault();
            }
          }}
          onKeyDown={(event) => {
            if (event.key !== 'Tab') {
              // Prevent viewer/global shortcuts from firing while a modal is open.
              event.stopPropagation();
            }
          }}
          className={`fixed left-1/2 top-1/2 z-50 -translate-x-1/2 -translate-y-1/2 p-0 bg-transparent border-0 max-h-[calc(100vh-2rem)] overflow-visible focus:outline-none w-[calc(100%-2rem)] ${className}`.trim()}
        >
          {/* Satisfy Radix Dialog Title presence check while keeping aria-labelledby={titleId} authoritative */}
          <Dialog.Title className="sr-only" aria-hidden="true">
            Dialog
          </Dialog.Title>
          {children}
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
};
