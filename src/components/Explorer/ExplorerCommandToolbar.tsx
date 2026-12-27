import React from 'react';
import { Search, FolderPlus, FileArchive, Upload, X } from 'lucide-react';
import { FormField } from '../ui';

export type SearchScope = 'folder' | 'all';

interface ExplorerCommandToolbarProps {
  searchQuery: string;
  onSearchQueryChange: (query: string) => void;
  searchScope: SearchScope;
  onSearchScopeChange: (scope: SearchScope) => void;
  searchInputRef?: React.RefObject<HTMLInputElement | null>;
  importingZip?: boolean;
  onCreateFolder: () => void;
  onTriggerZipImport: () => void;
  onTriggerUpload: () => void;
}

export const ExplorerCommandToolbar: React.FC<ExplorerCommandToolbarProps> = ({
  searchQuery,
  onSearchQueryChange,
  searchScope,
  onSearchScopeChange,
  searchInputRef,
  importingZip = false,
  onCreateFolder,
  onTriggerZipImport,
  onTriggerUpload,
}) => {
  return (
    <div
      data-testid="explorer-command-toolbar"
      className="px-4 py-2.5 border-b border-slate-200 flex flex-wrap items-center justify-between gap-3 bg-white shrink-0"
    >
      {/* Left: Scoped Search Input + Segmented Scope Toggle */}
      <div className="flex flex-wrap items-center gap-2.5 min-w-0 flex-1">
        <FormField
          label="Search workspace files and hashes"
          visuallyHiddenLabel
          className="w-full sm:w-60 lg:w-72"
        >
          {(controlProps) => (
            <div className="relative">
              <Search
                className="w-3.5 h-3.5 text-slate-400 absolute left-2.5 top-1/2 -translate-y-1/2 pointer-events-none"
                aria-hidden="true"
              />
              <input
                {...controlProps}
                ref={searchInputRef}
                type="text"
                placeholder="Search workspace files & hashes..."
                value={searchQuery}
                onChange={(e) => onSearchQueryChange(e.target.value)}
                className="w-full bg-slate-50 hover:bg-slate-100/80 focus:bg-white border border-slate-200 focus:border-blue-500 rounded-lg pl-8 pr-7 py-1.5 text-xs text-slate-800 placeholder:text-slate-400 transition-colors"
              />
              {searchQuery && (
                <button
                  type="button"
                  aria-label="Clear search query"
                  onClick={() => onSearchQueryChange('')}
                  className="absolute right-1.5 top-1/2 -translate-y-1/2 p-0.5 rounded text-slate-400 hover:text-slate-700 hover:bg-slate-200/70 transition-colors cursor-pointer"
                >
                  <X className="w-3.5 h-3.5" aria-hidden="true" />
                </button>
              )}
            </div>
          )}
        </FormField>

        {/* Segmented Scope Toggle */}
        <div
          role="group"
          aria-label="Search scope"
          className="inline-flex bg-slate-100 p-0.5 rounded-lg border border-slate-200 shrink-0"
        >
          <button
            type="button"
            aria-pressed={searchScope === 'folder'}
            onClick={() => onSearchScopeChange('folder')}
            className={`px-2.5 py-1 rounded-md text-xs font-medium transition-colors cursor-pointer select-none ${
              searchScope === 'folder'
                ? 'bg-blue-50 text-blue-600 font-semibold shadow-2xs'
                : 'text-slate-600 hover:text-slate-900'
            }`}
          >
            This Folder
          </button>
          <button
            type="button"
            aria-pressed={searchScope === 'all'}
            onClick={() => onSearchScopeChange('all')}
            className={`px-2.5 py-1 rounded-md text-xs font-medium transition-colors cursor-pointer select-none ${
              searchScope === 'all'
                ? 'bg-blue-50 text-blue-600 font-semibold shadow-2xs'
                : 'text-slate-600 hover:text-slate-900'
            }`}
          >
            All Folders
          </button>
        </div>
      </div>

      {/* Right: Folder & File Actions */}
      <div className="flex flex-wrap items-center gap-2 shrink-0">
        <button
          type="button"
          onClick={onCreateFolder}
          className="bg-white border border-slate-200 hover:bg-slate-50 text-slate-700 text-xs font-medium px-3 py-1.5 rounded-lg flex items-center gap-1.5 shadow-2xs transition-colors cursor-pointer select-none"
        >
          <FolderPlus className="w-3.5 h-3.5 text-slate-500 shrink-0" aria-hidden="true" />
          <span>New Folder</span>
        </button>
        <button
          type="button"
          onClick={onTriggerZipImport}
          disabled={importingZip}
          className="bg-white border border-slate-200 hover:bg-slate-50 text-slate-700 text-xs font-medium px-3 py-1.5 rounded-lg flex items-center gap-1.5 shadow-2xs transition-colors disabled:opacity-50 cursor-pointer select-none"
          title="Import and unpack a ZIP archive of course files directly into the active folder"
        >
          <FileArchive className="w-3.5 h-3.5 text-amber-500 shrink-0" aria-hidden="true" />
          <span>{importingZip ? 'Importing ZIP...' : 'Import ZIP'}</span>
        </button>
        <button
          type="button"
          onClick={onTriggerUpload}
          className="bg-blue-600 hover:bg-blue-700 text-white text-xs font-semibold px-3.5 py-1.5 rounded-lg flex items-center gap-1.5 shadow-2xs transition-colors cursor-pointer select-none"
        >
          <Upload className="w-3.5 h-3.5 shrink-0" aria-hidden="true" />
          <span>Upload File</span>
        </button>
      </div>
    </div>
  );
};
