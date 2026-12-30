import '@testing-library/jest-dom/vitest';

// Polyfills for Radix UI and @tanstack/react-virtual in jsdom
if (typeof globalThis.ResizeObserver === 'undefined') {
  globalThis.ResizeObserver = class ResizeObserver {
    constructor(_callback: ResizeObserverCallback) {}
    observe(_target: Element) {}
    unobserve(_target: Element) {}
    disconnect() {}
  };
}

if (typeof HTMLElement !== 'undefined') {
  if (typeof HTMLElement.prototype.hasPointerCapture !== 'function') {
    HTMLElement.prototype.hasPointerCapture = () => false;
  }
  if (typeof HTMLElement.prototype.setPointerCapture !== 'function') {
    HTMLElement.prototype.setPointerCapture = () => {};
  }
  if (typeof HTMLElement.prototype.releasePointerCapture !== 'function') {
    HTMLElement.prototype.releasePointerCapture = () => {};
  }
}

// Minimal HTMLDialogElement shim for jsdom 25, which does not implement
// showModal()/close() top-layer behavior or Escape -> cancel event dispatch.
if (typeof HTMLDialogElement !== 'undefined') {
  const openModalDialogs: HTMLDialogElement[] = [];

  if (typeof HTMLDialogElement.prototype.showModal !== 'function') {
    HTMLDialogElement.prototype.showModal = function showModal(this: HTMLDialogElement) {
      if (this.hasAttribute('open')) {
        throw new DOMException(
          "Failed to execute 'showModal' on 'HTMLDialogElement': The element already has an 'open' attribute, and therefore cannot be opened modally.",
          'InvalidStateError'
        );
      }
      this.setAttribute('open', '');
      const existingIndex = openModalDialogs.indexOf(this);
      if (existingIndex !== -1) {
        openModalDialogs.splice(existingIndex, 1);
      }
      openModalDialogs.push(this);
    };
  }

  if (typeof HTMLDialogElement.prototype.close !== 'function') {
    HTMLDialogElement.prototype.close = function close(this: HTMLDialogElement, returnValue?: string) {
      if (returnValue !== undefined) {
        this.returnValue = returnValue;
      }
      if (!this.hasAttribute('open')) {
        return;
      }
      this.removeAttribute('open');
      const idx = openModalDialogs.indexOf(this);
      if (idx !== -1) {
        openModalDialogs.splice(idx, 1);
      }
      this.dispatchEvent(new Event('close'));
    };
  }

  // Mirror native browser behavior: pressing Escape dispatches a cancelable
  // 'cancel' event on the topmost open modal <dialog>. Listen in the capture
  // phase so modal dialogs that stop keydown propagation from reaching window
  // still receive native cancel events in jsdom.
  document.addEventListener(
    'keydown',
    (event: KeyboardEvent) => {
      if (event.key !== 'Escape' || event.defaultPrevented) {
        return;
      }
      // Prune disconnected or closed dialogs
      for (let i = openModalDialogs.length - 1; i >= 0; i -= 1) {
        const candidate = openModalDialogs[i];
        if (!candidate.isConnected || !candidate.hasAttribute('open')) {
          openModalDialogs.splice(i, 1);
        }
      }
      const topDialog = openModalDialogs[openModalDialogs.length - 1];
      if (!topDialog) {
        return;
      }
      const cancelEvent = new Event('cancel', { cancelable: true });
      topDialog.dispatchEvent(cancelEvent);
      if (!cancelEvent.defaultPrevented) {
        topDialog.close();
      }
    },
    true
  );
}


