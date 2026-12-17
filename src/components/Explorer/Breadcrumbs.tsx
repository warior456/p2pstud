import React from 'react';
import { Home, ChevronRight } from 'lucide-react';
import { IconButton } from '../ui';

interface BreadcrumbsProps {
  paths: string[];
  onNavigate: (index: number) => void;
}

export const Breadcrumbs: React.FC<BreadcrumbsProps> = ({ paths, onNavigate }) => {
  return (
    <nav
      aria-label="Breadcrumb"
      className="flex flex-wrap items-center gap-1 text-sm text-gray-600 bg-gray-50 px-4 py-2 border-b border-gray-200"
    >
      <ol className="flex flex-wrap items-center gap-1">
        <li className="flex items-center">
          <IconButton
            label="Root workspace"
            title
            aria-current={paths.length === 0 ? 'page' : undefined}
            onClick={() => onNavigate(-1)}
            className="flex items-center text-gray-600 hover:text-blue-600 transition-colors p-1 rounded hover:bg-gray-200"
          >
            <Home className="w-4 h-4" />
          </IconButton>
        </li>

        {paths.map((segment, index) => {
          const isCurrent = index === paths.length - 1;
          return (
            <li key={index} className="flex items-center space-x-1">
              <ChevronRight className="w-4 h-4 text-gray-400" aria-hidden="true" />
              <button
                type="button"
                aria-current={isCurrent ? 'page' : undefined}
                onClick={() => onNavigate(index)}
                className={`px-1.5 py-0.5 rounded transition-colors ${
                  isCurrent
                    ? 'font-semibold text-gray-900 bg-gray-200 cursor-default'
                    : 'text-gray-600 hover:text-blue-600 hover:bg-gray-200'
                }`}
              >
                {segment}
              </button>
            </li>
          );
        })}
      </ol>
    </nav>
  );
};

