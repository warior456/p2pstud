import React from 'react';
import { House, ChevronRight, Lock, Globe } from 'lucide-react';
import { IconButton } from '../ui';

interface BreadcrumbsProps {
  paths: string[];
  onNavigate: (index: number) => void;
  workspaceMode?: 'public' | 'private';
  isGlobalSearchScope?: boolean;
}

export const Breadcrumbs: React.FC<BreadcrumbsProps> = ({
  paths,
  onNavigate,
  workspaceMode,
  isGlobalSearchScope = false,
}) => {
  return (
    <nav
      aria-label="Breadcrumb"
      className="flex flex-wrap items-center gap-1 text-sm text-gray-600 bg-gray-50 px-4 py-2 border-b border-gray-200"
    >
      <ol
        className={`flex flex-wrap items-center gap-1 transition-opacity ${
          isGlobalSearchScope ? 'opacity-50' : ''
        }`}
      >
        <li className="flex items-center">
          <IconButton
            label="Root workspace"
            title
            aria-current={paths.length === 0 ? 'page' : undefined}
            onClick={() => onNavigate(-1)}
            className="flex items-center text-gray-600 hover:text-blue-600 transition-colors p-1 rounded hover:bg-gray-200"
          >
            <House className="w-4 h-4" />
          </IconButton>
        </li>

        {paths.map((segment, index) => {
          const isCurrent = index === paths.length - 1;
          const isRootSegment = index === 0;
          return (
            <li key={index} className="flex items-center space-x-1">
              <ChevronRight className="w-4 h-4 text-gray-400" aria-hidden="true" />
              <button
                type="button"
                aria-current={isCurrent ? 'page' : undefined}
                onClick={() => onNavigate(index)}
                className={`inline-flex items-center gap-1.5 px-2 py-0.5 rounded-md transition-colors ${
                  isCurrent
                    ? 'font-semibold text-gray-900 bg-gray-200/80 cursor-default'
                    : 'text-gray-600 hover:text-blue-600 hover:bg-gray-200'
                }`}
              >
                <span className="truncate max-w-[220px]">{segment}</span>
                {isRootSegment && workspaceMode && (
                  <span
                    className={`inline-flex items-center gap-1 px-1.5 py-0.5 rounded text-[10px] font-semibold shrink-0 ${
                      workspaceMode === 'private'
                        ? 'bg-indigo-100 text-indigo-700'
                        : 'bg-amber-100 text-amber-800'
                    }`}
                  >
                    {workspaceMode === 'private' ? (
                      <Lock className="w-2.5 h-2.5" aria-hidden="true" />
                    ) : (
                      <Globe className="w-2.5 h-2.5" aria-hidden="true" />
                    )}
                    {workspaceMode === 'private' ? 'Private' : 'Public'}
                  </span>
                )}
              </button>
            </li>
          );
        })}
      </ol>
      {isGlobalSearchScope && (
        <span
          data-testid="breadcrumbs-global-scope-pill"
          className="inline-flex items-center gap-1 px-2 py-0.5 rounded-full text-[11px] font-semibold bg-blue-50 text-blue-700 border border-blue-200 ml-2 shrink-0"
        >
          <Globe className="w-3 h-3" aria-hidden="true" />
          <span>All Folders</span>
        </span>
      )}
    </nav>
  );
};

