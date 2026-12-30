import { render, screen, fireEvent, waitFor } from '@testing-library/react';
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
      status: 'uploading',
    },
    {
      id: 'item-2',
      name: 'Dataset.csv',
      size_bytes: 1048576,
      status: 'completed',
    },
  ];

  it('renders nothing when upload queue is empty', () => {
    const { container } = render(
      <UploadQueueDrawer queue={[]} onDismiss={vi.fn()} onClearAll={vi.fn()} />
    );
    expect(container.firstChild).toBeNull();
  });

  it('renders active uploads with truthful stage labels and zero fabricated percentages', () => {
    render(
      <UploadQueueDrawer
        queue={[
          {
            id: 'item-prep',
            name: 'Outline.docx',
            size_bytes: 2048,
            status: 'preparing',
          },
          ...mockQueue,
        ]}
        onDismiss={vi.fn()}
        onClearAll={vi.fn()}
      />
    );

    expect(screen.getByText(/Uploading 2 files\.\.\./i)).toBeInTheDocument();
    expect(screen.getByText('Outline.docx')).toBeInTheDocument();
    expect(screen.getByText('LectureNotes.pdf')).toBeInTheDocument();
    expect(screen.getByText('Dataset.csv')).toBeInTheDocument();
    expect(screen.getByText('Preparing file')).toBeInTheDocument();
    expect(screen.getByText('Uploading to swarm')).toBeInTheDocument();
    expect(screen.getByText('Uploaded')).toBeInTheDocument();
    expect(screen.queryByText(/%/)).not.toBeInTheDocument();

    const activeBar = screen.getByRole('progressbar', { name: /Upload progress for LectureNotes\.pdf/i });
    expect(activeBar).not.toHaveAttribute('aria-valuenow');
    const completedBar = screen.getByRole('progressbar', { name: /Upload progress for Dataset\.csv/i });
    expect(completedBar).toHaveAttribute('aria-valuenow', '100');
  });

  it('renders wrapped error details with title tooltip and Retry button beside Dismiss', () => {
    const onRetry = vi.fn();
    const onDismiss = vi.fn();
    const longError =
      'Disk quota exceeded: free space in Cache & Quota settings or pick a smaller file.';

    render(
      <UploadQueueDrawer
        queue={[
          {
            id: 'item-1',
            name: 'Midterm_Slides.pdf',
            size_bytes: 42800000,
            status: 'uploading',
          },
          {
            id: 'item-err',
            name: 'Lab3_Dataset.csv',
            size_bytes: 64200000,
            status: 'error',
            error: longError,
          },
        ]}
        onDismiss={onDismiss}
        onRetry={onRetry}
        onClearAll={vi.fn()}
      />
    );

    expect(screen.getByText('Uploading 1 file · 1 failed')).toBeInTheDocument();

    const errorText = screen.getByText(longError);
    expect(errorText).toHaveAttribute('title', longError);
    expect(errorText).not.toHaveClass('truncate');
    expect(errorText).not.toHaveClass('max-w-[200px]');
    expect(errorText).toHaveClass('break-words');

    const retryBtn = screen.getByRole('button', { name: /Retry Lab3_Dataset\.csv/i });
    fireEvent.click(retryBtn);
    expect(onRetry).toHaveBeenCalledWith('item-err');

    const errorBar = screen.getByRole('progressbar', {
      name: /Upload progress for Lab3_Dataset\.csv/i,
    });
    expect(errorBar).toHaveAttribute('aria-valuenow', '0');

    const dismissErrBtn = screen.getByRole('button', { name: /Dismiss Lab3_Dataset\.csv/i });
    fireEvent.click(dismissErrBtn);
    expect(onDismiss).toHaveBeenCalledWith('item-err');
  });

  it('renders accurate all-failed and partial-failed headers, subtitles, and aria-valuenow="0" on errors', () => {
    const { rerender } = render(
      <UploadQueueDrawer
        queue={[
          {
            id: 'err-1',
            name: 'Broken.pdf',
            size_bytes: 1024,
            status: 'error',
            error: 'Network timeout',
          },
        ]}
        onDismiss={vi.fn()}
        onRetry={vi.fn()}
        onClearAll={vi.fn()}
      />
    );

    expect(screen.getByText('1 upload failed')).toBeInTheDocument();
    expect(screen.getByText('Review error details to retry or dismiss')).toBeInTheDocument();
    expect(screen.queryByText(/Upload completed/i)).not.toBeInTheDocument();
    expect(screen.queryByText(/All files ready/i)).not.toBeInTheDocument();
    expect(
      screen.getByRole('progressbar', { name: /Upload progress for Broken\.pdf/i })
    ).toHaveAttribute('aria-valuenow', '0');

    rerender(
      <UploadQueueDrawer
        queue={[
          {
            id: 'ok-1',
            name: 'Notes.pdf',
            size_bytes: 2048,
            status: 'completed',
          },
          {
            id: 'err-1',
            name: 'Broken.pdf',
            size_bytes: 1024,
            status: 'error',
            error: 'Network timeout',
          },
        ]}
        onDismiss={vi.fn()}
        onRetry={vi.fn()}
        onClearAll={vi.fn()}
      />
    );

    expect(screen.getByText('1 uploaded · 1 failed')).toBeInTheDocument();
    expect(
      screen.getByText(/Some uploads failed — retry or dismiss below/i)
    ).toBeInTheDocument();
    expect(
      screen.getByRole('progressbar', { name: /Upload progress for Notes\.pdf/i })
    ).toHaveAttribute('aria-valuenow', '100');
    expect(
      screen.getByRole('progressbar', { name: /Upload progress for Broken\.pdf/i })
    ).toHaveAttribute('aria-valuenow', '0');
  });

  it('requires confirmation to dismiss an active uploading item and dismisses completed items immediately', async () => {
    const onDismiss = vi.fn();
    render(
      <UploadQueueDrawer queue={mockQueue} onDismiss={onDismiss} onClearAll={vi.fn()} />
    );

    const dismissButtons = screen.getAllByTitle('Dismiss');
    // Dismissing completed item (Dataset.csv, index 1) calls onDismiss immediately
    fireEvent.click(dismissButtons[1]);
    expect(onDismiss).toHaveBeenCalledWith('item-2');

    // Dismissing active uploading item (LectureNotes.pdf, index 0) requires confirmation
    onDismiss.mockClear();
    fireEvent.click(dismissButtons[0]);
    expect(onDismiss).not.toHaveBeenCalled();

    const confirmBtn = await screen.findByRole('button', { name: /Hide Upload/i });
    fireEvent.click(confirmBtn);
    await waitFor(() => {
      expect(onDismiss).toHaveBeenCalledWith('item-1');
    });
  });

  it('requires confirmation when clicking dismiss all while active uploads are running', async () => {
    const onClearAll = vi.fn();
    render(
      <UploadQueueDrawer queue={mockQueue} onDismiss={vi.fn()} onClearAll={onClearAll} />
    );

    const dismissAllBtn = screen.getByTitle('Dismiss all');
    fireEvent.click(dismissAllBtn);
    expect(onClearAll).not.toHaveBeenCalled();

    const confirmBtn = await screen.findByRole('button', { name: /Dismiss Queue/i });
    fireEvent.click(confirmBtn);
    await waitFor(() => {
      expect(onClearAll).toHaveBeenCalledTimes(1);
    });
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

    // Sibling Dismiss all button works via keyboard without toggling collapse (confirms active queue)
    const dismissAllBtn = screen.getByRole('button', { name: /Dismiss all uploads/i });
    expect(dismissAllBtn).toHaveClass('focus-visible:ring-2');
    dismissAllBtn.focus();
    await user.keyboard('{Enter}');
    await user.click(await screen.findByRole('button', { name: /Dismiss Queue/i }));
    expect(onClearAll).toHaveBeenCalledTimes(1);
    expect(toggleBtn).toHaveAttribute('aria-expanded', 'true');

    // Individual completed item dismiss button works via keyboard immediately
    const dismissItemBtn = screen.getByRole('button', { name: /Dismiss Dataset\.csv/i });
    dismissItemBtn.focus();
    await user.keyboard('{Enter}');
    expect(onDismiss).toHaveBeenCalledWith('item-2');
  });
});

