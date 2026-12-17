import React from 'react';
import { ChevronDown, ChevronUp } from 'lucide-react';

export interface DisclosureHeaderProps {
  isExpanded: boolean;
  controlsId: string;
  onToggle: () => void;
  toggleLabel?: string;
  toggleTitle?: string;
  children: React.ReactNode;
  actions?: React.ReactNode;
  className?: string;
  toggleClassName?: string;
}

export const DisclosureHeader: React.FC<DisclosureHeaderProps> = ({
  isExpanded,
  controlsId,
  onToggle,
  toggleLabel,
  toggleTitle,
  children,
  actions,
  className = 'flex items-center justify-between gap-2 px-4 py-3 bg-gray-900 text-white select-none',
  toggleClassName = 'flex-1 min-w-0 flex items-center justify-between gap-2.5 text-left rounded-md py-0.5 px-1 -mx-1 hover:bg-gray-800/70 transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-400 focus-visible:ring-offset-1 focus-visible:ring-offset-gray-900',
}) => {
  return (
    <div className={className}>
      <button
        type="button"
        aria-expanded={isExpanded}
        aria-controls={controlsId}
        aria-label={toggleLabel}
        title={toggleTitle ?? (isExpanded ? 'Collapse' : 'Expand')}
        onClick={onToggle}
        className={toggleClassName}
      >
        <span className="flex items-center gap-2.5 min-w-0">{children}</span>
        <span className="p-1 text-gray-400 shrink-0" aria-hidden="true">
          {isExpanded ? (
            <ChevronDown className="w-4 h-4" />
          ) : (
            <ChevronUp className="w-4 h-4" />
          )}
        </span>
      </button>

      {actions && (
        <div className="flex items-center gap-1.5 shrink-0">{actions}</div>
      )}
    </div>
  );
};
