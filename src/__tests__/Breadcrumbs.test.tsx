import { render, screen, fireEvent } from '@testing-library/react';
import { describe, it, expect, vi } from 'vitest';
import { Breadcrumbs } from '../components/Explorer/Breadcrumbs';

describe('Breadcrumbs Component', () => {
  it('invokes onNavigate(-1) when the root home button is clicked', () => {
    const onNavigate = vi.fn();
    render(<Breadcrumbs paths={['Shared Cloud', 'CS101', 'Slides']} onNavigate={onNavigate} />);

    const rootBtn = screen.getByTitle('Root workspace');
    fireEvent.click(rootBtn);

    expect(onNavigate).toHaveBeenCalledTimes(1);
    expect(onNavigate).toHaveBeenCalledWith(-1);
  });

  it('renders all path segments and passes the clicked segment index to onNavigate', () => {
    const onNavigate = vi.fn();
    const paths = ['Shared Cloud', 'CS101', 'Week 3'];
    render(<Breadcrumbs paths={paths} onNavigate={onNavigate} />);

    fireEvent.click(screen.getByRole('button', { name: 'Shared Cloud' }));
    expect(onNavigate).toHaveBeenLastCalledWith(0);

    fireEvent.click(screen.getByRole('button', { name: 'CS101' }));
    expect(onNavigate).toHaveBeenLastCalledWith(1);

    fireEvent.click(screen.getByRole('button', { name: 'Week 3' }));
    expect(onNavigate).toHaveBeenLastCalledWith(2);

    expect(onNavigate).toHaveBeenCalledTimes(3);
  });

  it('renders only the root button when paths is empty', () => {
    const onNavigate = vi.fn();
    render(<Breadcrumbs paths={[]} onNavigate={onNavigate} />);

    const buttons = screen.getAllByRole('button');
    expect(buttons).toHaveLength(1);
    expect(buttons[0]).toHaveAttribute('title', 'Root workspace');

    fireEvent.click(buttons[0]);
    expect(onNavigate).toHaveBeenCalledWith(-1);
  });
});
