import React, { createContext, useCallback, useContext, useEffect, useId, useMemo, useRef, useState } from 'react';
import { TriangleExclamationPoint, ShieldExclamationPoint, MessageSquare } from 'lucide-react';
import { Toaster } from 'sonner';
import { ModalDialog } from './ModalDialog';
import { FormField } from '../ui';
import { dismissToastById, notifyToast, type EnqueueToastOptions } from '../../utils/notify';

export interface ConfirmDialogOptions {
  title: string;
  message: string;
  confirmLabel?: string;
  cancelLabel?: string;
  variant?: 'default' | 'warning' | 'danger';
}

export interface PromptDialogOptions {
  title: string;
  message?: string;
  label?: string;
  placeholder?: string;
  defaultValue?: string;
  confirmLabel?: string;
  cancelLabel?: string;
  required?: boolean;
}

type DialogRequest =
  | {
      kind: 'confirm';
      options: ConfirmDialogOptions;
      resolve: (accepted: boolean) => void;
    }
  | {
      kind: 'prompt';
      options: PromptDialogOptions;
      resolve: (value: string | null) => void;
    };

export interface DialogContextValue {
  confirm: (options: ConfirmDialogOptions) => Promise<boolean>;
  prompt: (options: PromptDialogOptions) => Promise<string | null>;
  notify: (message: string, options?: EnqueueToastOptions) => string;
}

const DialogContext = createContext<DialogContextValue | null>(null);

interface ActiveDialogViewProps {
  request: DialogRequest | null;
  onResolveConfirm: (accepted: boolean) => void;
  onResolvePrompt: (value: string | null) => void;
}

const ActiveDialogView: React.FC<ActiveDialogViewProps> = ({
  request,
  onResolveConfirm,
  onResolvePrompt,
}) => {
  const titleId = useId();
  const descriptionId = useId();
  const inputRef = useRef<HTMLInputElement>(null);
  const confirmButtonRef = useRef<HTMLButtonElement>(null);
  const [draft, setDraft] = useState<string>('');
  const lastRequestRef = useRef<DialogRequest | null>(null);

  if (request !== lastRequestRef.current) {
    lastRequestRef.current = request;
    if (request?.kind === 'prompt') {
      setDraft(request.options.defaultValue ?? '');
    }
  }

  if (!request) return null;

  if (request.kind === 'confirm') {
    const {
      title,
      message,
      confirmLabel = 'Confirm',
      cancelLabel = 'Cancel',
      variant = 'default',
    } = request.options;

    const iconStyles =
      variant === 'danger'
        ? 'bg-red-50 text-red-600 border-red-200'
        : variant === 'warning'
        ? 'bg-amber-50 text-amber-600 border-amber-200'
        : 'bg-blue-50 text-blue-600 border-blue-200';

    const confirmBtnStyles =
      variant === 'danger'
        ? 'bg-red-600 hover:bg-red-700 text-white'
        : variant === 'warning'
        ? 'bg-amber-600 hover:bg-amber-700 text-white'
        : 'bg-blue-600 hover:bg-blue-700 text-white';

    return (
      <ModalDialog
        isOpen
        onClose={() => onResolveConfirm(false)}
        titleId={titleId}
        descriptionId={descriptionId}
        role="alertdialog"
        initialFocusRef={confirmButtonRef}
        className="max-w-md"
        backdropClassName="bg-black/60 backdrop-blur-sm"
      >
        <div className="bg-white rounded-xl shadow-2xl w-full border border-gray-200 p-6 space-y-4">
          <div className="flex items-start gap-3">
            <div
              className={`w-10 h-10 rounded-full flex items-center justify-center border shrink-0 ${iconStyles}`}
            >
              {variant === 'danger' ? (
                <ShieldExclamationPoint className="w-5 h-5" aria-hidden="true" />
              ) : (
                <TriangleExclamationPoint className="w-5 h-5" aria-hidden="true" />
              )}
            </div>
            <div className="min-w-0 flex-1">
              <h3 id={titleId} className="text-sm font-bold text-gray-900">
                {title}
              </h3>
              <p
                id={descriptionId}
                className="text-xs text-gray-600 mt-1.5 leading-relaxed whitespace-pre-line break-words"
              >
                {message}
              </p>
            </div>
          </div>

          <div className="flex items-center justify-end gap-2 pt-2 border-t border-gray-100">
            <button
              type="button"
              onClick={() => onResolveConfirm(false)}
              className="px-3.5 py-1.5 text-xs text-gray-700 hover:bg-gray-100 rounded-lg font-medium cursor-pointer"
            >
              {cancelLabel}
            </button>
            <button
              ref={confirmButtonRef}
              type="button"
              onClick={() => onResolveConfirm(true)}
              className={`px-4 py-1.5 text-xs rounded-lg font-semibold shadow-xs cursor-pointer ${confirmBtnStyles}`}
            >
              {confirmLabel}
            </button>
          </div>
        </div>
      </ModalDialog>
    );
  }

  const {
    title,
    message,
    label = title,
    placeholder = '',
    confirmLabel = 'Confirm',
    cancelLabel = 'Cancel',
    required = false,
  } = request.options;

  const canSubmit = !required || draft.trim().length > 0;

  return (
    <ModalDialog
      isOpen
      onClose={() => onResolvePrompt(null)}
      titleId={titleId}
      descriptionId={message ? descriptionId : undefined}
      role="dialog"
      initialFocusRef={inputRef}
      className="max-w-md"
      backdropClassName="bg-black/50 backdrop-blur-sm"
    >
      <div className="bg-white rounded-xl shadow-2xl w-full border border-gray-200 p-6 space-y-4">
        <div className="flex items-start gap-3">
          <div className="w-9 h-9 rounded-full bg-blue-50 text-blue-600 border border-blue-200 flex items-center justify-center shrink-0">
            <MessageSquare className="w-4 h-4" aria-hidden="true" />
          </div>
          <div className="min-w-0 flex-1">
            <h3 id={titleId} className="text-sm font-bold text-gray-900">
              {title}
            </h3>
            {message && (
              <p
                id={descriptionId}
                className="text-xs text-gray-600 mt-1 leading-relaxed whitespace-pre-line break-words max-h-48 overflow-y-auto"
              >
                {message}
              </p>
            )}
          </div>
        </div>

        <form
          onSubmit={(e) => {
            e.preventDefault();
            if (!canSubmit) return;
            onResolvePrompt(draft);
          }}
          className="space-y-4"
        >
          <FormField
            label={label}
            visuallyHiddenLabel
          >
            {(controlProps) => (
              <input
                {...controlProps}
                ref={inputRef}
                type="text"
                value={draft}
                onChange={(e) => setDraft(e.target.value)}
                placeholder={placeholder}
                className="w-full px-3 py-2 text-xs bg-white border border-gray-300 rounded-lg text-gray-900 placeholder-gray-400 focus:border-blue-500 shadow-2xs"
              />
            )}
          </FormField>

          <div className="flex items-center justify-end gap-2 pt-2 border-t border-gray-100">
            <button
              type="button"
              onClick={() => onResolvePrompt(null)}
              className="px-3.5 py-1.5 text-xs text-gray-700 hover:bg-gray-100 rounded-lg font-medium cursor-pointer"
            >
              {cancelLabel}
            </button>
            <button
              type="submit"
              disabled={!canSubmit}
              className="px-4 py-1.5 text-xs bg-blue-600 hover:bg-blue-700 disabled:opacity-50 text-white rounded-lg font-semibold shadow-xs cursor-pointer"
            >
              {confirmLabel}
            </button>
          </div>
        </form>
      </div>
    </ModalDialog>
  );
};

function useDialogQueueState() {
  const [queue, setQueue] = useState<DialogRequest[]>([]);

  const confirm = useCallback((options: ConfirmDialogOptions): Promise<boolean> => {
    return new Promise<boolean>((resolve) => {
      setQueue((prev) => [...prev, { kind: 'confirm', options, resolve }]);
    });
  }, []);

  const prompt = useCallback((options: PromptDialogOptions): Promise<string | null> => {
    return new Promise<string | null>((resolve) => {
      setQueue((prev) => [...prev, { kind: 'prompt', options, resolve }]);
    });
  }, []);

  const activeRequest = queue[0] ?? null;

  const handleResolveConfirm = useCallback((accepted: boolean) => {
    setQueue((prev) => {
      const [current, ...rest] = prev;
      if (current?.kind === 'confirm') {
        current.resolve(accepted);
      }
      return rest;
    });
  }, []);

  const handleResolvePrompt = useCallback((value: string | null) => {
    setQueue((prev) => {
      const [current, ...rest] = prev;
      if (current?.kind === 'prompt') {
        current.resolve(value);
      }
      return rest;
    });
  }, []);

  const dialogElement = activeRequest ? (
    <ActiveDialogView
      request={activeRequest}
      onResolveConfirm={handleResolveConfirm}
      onResolvePrompt={handleResolvePrompt}
    />
  ) : null;

  return {
    confirm,
    prompt,
    dialogElement,
  };
}

export const DialogProvider: React.FC<{ children: React.ReactNode }> = ({ children }) => {
  const { confirm, prompt, dialogElement } = useDialogQueueState();

  useEffect(() => {
    return () => {
      dismissToastById();
    };
  }, []);

  const value = useMemo<DialogContextValue>(
    () => ({
      confirm,
      prompt,
      notify: notifyToast,
    }),
    [confirm, prompt]
  );

  return (
    <DialogContext.Provider value={value}>
      {children}
      {dialogElement}
      <Toaster
        theme="light"
        position="top-right"
        visibleToasts={2}
        richColors
        closeButton
        toastOptions={{
          className: 'text-xs font-medium',
        }}
      />
    </DialogContext.Provider>
  );
};

/**
 * Unified hook for non-blocking Radix Confirm/Prompt dialogs and Sonner toasts.
 * Inside `<DialogProvider>` (production App), `dialogHost` is `null` (handled by root provider).
 * Outside `<DialogProvider>` (isolated component tests), `dialogHost` renders a local Radix dialog.
 */
export function useDialog() {
  const ctx = useContext(DialogContext);
  const local = useDialogQueueState();

  const confirm = ctx ? ctx.confirm : local.confirm;
  const prompt = ctx ? ctx.prompt : local.prompt;
  const notify = ctx ? ctx.notify : notifyToast;
  const dialogHost = ctx ? null : local.dialogElement;

  return { confirm, prompt, notify, dialogHost };
}

export function useConfirmDialog() {
  const { confirm, dialogHost } = useDialog();
  return { confirm, dialogHost };
}

export function usePromptDialog() {
  const { prompt, dialogHost } = useDialog();
  return { prompt, dialogHost };
}
