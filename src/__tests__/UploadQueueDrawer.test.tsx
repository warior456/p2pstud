import { render, screen, fireEvent } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, it, expect, vi } from 'vitest';
import { UploadQueueDrawer } from '../components/Explorer/UploadQueueDrawer';
import { UploadItem } from '../types';

describe('UploadQueueDrawer Component', () => {
  const mockQueue: UploadItem[] = [
    {
      id: 'item-1',
      name: 'LectureNotes.pdf',
      size_bytes: 5242880,
      progress: 65,
      status: 'uploading',
    },
    {
      id: 'item-2',
      name: 'Dataset.csv',
      size_bytes: 1048576,
      progress: 100,
      status: 'completed',
    },
  ];

  it('renders nothing when upload queue is empty', () => {
    const { container } = render(
      <UploadQueueDrawer queue={[]} onDismiss={vi.fn()} onClearAll={vi.fn()} />
    );
    expect(container.firstChild).toBeNull();
  });

  it('renders active uploads and file items', () => {
    render(
      <UploadQueueDrawer queue={mockQueue} onDismiss={vi.fn()} onClearAll={vi.fn()} />
    );

    expect(screen.getByText(/Uploading 1 file\.\.\./i)).toBeInTheDocument();
    expect(screen.getByText('LectureNotes.pdf')).toBeInTheDocument();
    expect(screen.getByText('Dataset.csv')).toBeInTheDocument();
    expect(screen.getByText(/65%/i)).toBeInTheDocument();
    expect(screen.getByText(/100%/i)).toBeInTheDocument();
  });

  it('calls onDismiss when clicking dismiss button on item', () => {
    const onDismiss = vi.fn();
    render(
      <UploadQueueDrawer queue={mockQueue} onDismiss={onDismiss} onClearAll={vi.fn()} />
    );

    const dismissButtons = screen.getAllByTitle('Dismiss');
    fireEvent.click(dismissButtons[0]);

    expect(onDismiss).toHaveBeenCalledWith('item-1');
  });

  it('calls onClearAll when clicking dismiss all in header', () => {
    const onClearAll = vi.fn();
    render(
      <UploadQueueDrawer queue={mockQueue} onDismiss={vi.fn()} onClearAll={onClearAll} />
    );

    const dismissAllBtn = screen.getByTitle('Dismiss all');
    fireEvent.click(dismissAllBtn);

    expect(onClearAll).toHaveBeenCalled();
  });

  it('toggles drawer collapse/expand via keyboard with aria-expanded and aria-controls without nesting buttons', async () => {
    const user = userEvent.setup();
    const onClearAll = vi.fn();
    const onDismiss = vi.fn();

    const { container } = render(
      <UploadQueueDrawer queue={mockQueue} onDismiss={onDismiss} onClearAll={onClearAll} />
    );

    // Ensure no nested buttons exist in the drawer
    const buttons = container.querySelectorAll('button');
    buttons.forEach((btn) => {
      expect(btn.querySelector('button')).toBeNull();
    });

    const toggleBtn = screen.getByRole('button', { name: /Uploading 1 file\.\.\./i });
    expect(toggleBtn).toHaveAttribute('aria-expanded', 'true');
    const controlsId = toggleBtn.getAttribute('aria-controls');
    expect(controlsId).toBeTruthy();
    expect(document.getElementById(controlsId!)).toBeInTheDocument();

    // Collapse with Enter
    toggleBtn.focus();
    await user.keyboard('{Enter}');
    expect(toggleBtn).toHaveAttribute('aria-expanded', 'false');
    expect(screen.queryByText('LectureNotes.pdf')).not.toBeInTheDocument();
    expect(onClearAll).not.toHaveBeenCalled();

    // Expand with Space
    await user.keyboard(' ');
    expect(toggleBtn).toHaveAttribute('aria-expanded', 'true');
    expect(screen.getByText('LectureNotes.pdf')).toBeInTheDocument();

    // Sibling Dismiss all button works via keyboard without toggling collapse
    const dismissAllBtn = screen.getByRole('button', { name: /Dismiss all uploads/i });
    expect(dismissAllBtn).toHaveClass('focus-visible:ring-2');
    dismissAllBtn.focus();
    await user.keyboard('{Enter}');
    expect(onClearAll).toHaveBeenCalledTimes(1);
    expect(toggleBtn).toHaveAttribute('aria-expanded', 'true');

    // Individual item dismiss button works via keyboard
    const dismissItemBtn = screen.getByRole('button', { name: /Dismiss LectureNotes\.pdf/i });
    dismissItemBtn.focus();
    await user.keyboard('{Enter}');
    expect(onDismiss).toHaveBeenCalledWith('item-1');
  });
});

