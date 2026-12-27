import React, { useState, useEffect, useRef, useMemo } from 'react';
import { ChevronDown, Check } from 'lucide-react';

export type BannerId =
  | 'offline'
  | 'pending-deletion'
  | 'unrecognized-network'
  | 'sole-seed'
  | 'importing';

export interface BannerRailItem {
  id: BannerId;
  /** Lower number = higher priority (1 = highest). */
  priority: number;
  /** Short label displayed in the overflow alert switcher menu. */
  label: string;
  /** Compact summary line displayed in the overflow alert switcher menu. */
  summary: string;
  /** Visual tone for the switcher pill so it harmonizes with the active banner. */
  pillTone?: 'amber' | 'rose' | 'indigo' | 'dark' | 'emerald';
  /** Render function receiving the overflow switcher element (or null if <= 1 active banner). */
  render: (overflowSwitcher: React.ReactNode) => React.ReactNode;
}

interface BannerRailProps {
  banners: BannerRailItem[];
}

const PILL_TONE_CLASSES: Record<NonNullable<BannerRailItem['pillTone']>, string> = {
  amber:
    'text-amber-900 bg-white/85 hover:bg-white border-amber-300 focus-visible:ring-amber-600',
  rose:
    'text-rose-900 bg-white/85 hover:bg-white border-rose-300 focus-visible:ring-rose-600',
  indigo:
    'text-indigo-900 bg-white/85 hover:bg-white border-indigo-300 focus-visible:ring-indigo-600',
  dark:
    'text-white bg-white/15 hover:bg-white/25 border-white/30 focus-visible:ring-cyan-300',
  emerald:
    'text-emerald-900 bg-white/85 hover:bg-white border-emerald-300 focus-visible:ring-emerald-600',
};

export const BannerRail: React.FC<BannerRailProps> = ({ banners }) => {
  const [selectedId, setSelectedId] = useState<BannerId | null>(null);
  const [isMenuOpen, setIsMenuOpen] = useState(false);
  const switcherContainerRef = useRef<HTMLDivElement>(null);
  const switcherButtonRef = useRef<HTMLButtonElement>(null);

  const sortedBanners = useMemo(
    () => [...banners].sort((a, b) => a.priority - b.priority),
    [banners]
  );

  // If the user's manually selected banner is no longer active, reset to highest priority.
  useEffect(() => {
    if (selectedId && !sortedBanners.some((b) => b.id === selectedId)) {
      setSelectedId(null);
    }
    if (sortedBanners.length <= 1) {
      setIsMenuOpen(false);
    }
  }, [sortedBanners, selectedId]);

  // Close switcher menu on outside click or Escape key.
  useEffect(() => {
    if (!isMenuOpen) return;

    const handlePointerDown = (event: MouseEvent) => {
      if (
        switcherContainerRef.current &&
        !switcherContainerRef.current.contains(event.target as Node)
      ) {
        setIsMenuOpen(false);
      }
    };

    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.preventDefault();
        setIsMenuOpen(false);
        switcherButtonRef.current?.focus();
      }
    };

    document.addEventListener('mousedown', handlePointerDown);
    document.addEventListener('keydown', handleKeyDown);
    return () => {
      document.removeEventListener('mousedown', handlePointerDown);
      document.removeEventListener('keydown', handleKeyDown);
    };
  }, [isMenuOpen]);

  if (sortedBanners.length === 0) {
    return null;
  }

  const activeBanner =
    (selectedId ? sortedBanners.find((b) => b.id === selectedId) : undefined) ??
    sortedBanners[0];

  const hiddenCount = sortedBanners.length - 1;
  const pillClasses = PILL_TONE_CLASSES[activeBanner.pillTone ?? 'amber'];

  const overflowSwitcher =
    hiddenCount > 0 ? (
      <div ref={switcherContainerRef} className="relative shrink-0">
        <button
          ref={switcherButtonRef}
          type="button"
          aria-haspopup="menu"
          aria-expanded={isMenuOpen}
          aria-label={`View ${hiddenCount} more ${hiddenCount === 1 ? 'alert' : 'alerts'}`}
          onClick={() => setIsMenuOpen((prev) => !prev)}
          className={`inline-flex items-center gap-1 px-2.5 py-1 text-[11px] font-medium border rounded-full transition-colors cursor-pointer select-none focus-visible:outline-none focus-visible:ring-2 ${pillClasses}`}
        >
          <span>
            +{hiddenCount} more {hiddenCount === 1 ? 'alert' : 'alerts'}
          </span>
          <ChevronDown
            className={`w-3 h-3 transition-transform ${isMenuOpen ? 'rotate-180' : ''}`}
            aria-hidden="true"
          />
        </button>

        {isMenuOpen && (
          <div
            role="menu"
            aria-label="Active system alerts"
            className="absolute right-0 mt-1.5 w-72 max-w-[calc(100vw-2rem)] bg-white text-slate-800 rounded-lg shadow-xl border border-slate-200 py-1 z-40"
          >
            <div className="px-3 py-1.5 border-b border-slate-100 text-[10px] font-semibold uppercase tracking-wider text-slate-500">
              Active Alerts ({sortedBanners.length})
            </div>
            {sortedBanners.map((banner) => {
              const isCurrent = banner.id === activeBanner.id;
              return (
                <button
                  key={banner.id}
                  type="button"
                  role="menuitemradio"
                  aria-checked={isCurrent}
                  onClick={() => {
                    setSelectedId(banner.id);
                    setIsMenuOpen(false);
                  }}
                  className={`w-full text-left px-3 py-2 flex items-start justify-between gap-2 text-xs transition-colors cursor-pointer focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-blue-500 ${
                    isCurrent ? 'bg-blue-50/70 text-slate-900' : 'hover:bg-slate-50 text-slate-700'
                  }`}
                >
                  <div className="min-w-0">
                    <div className="font-semibold truncate">{banner.label}</div>
                    <div className="text-[11px] text-slate-500 truncate mt-0.5">
                      {banner.summary}
                    </div>
                  </div>
                  {isCurrent && (
                    <Check className="w-3.5 h-3.5 text-blue-600 shrink-0 mt-0.5" aria-hidden="true" />
                  )}
                </button>
              );
            })}
          </div>
        )}
      </div>
    ) : null;

  return (
    <div data-testid="banner-rail" className="w-full shrink-0 relative z-20">
      {activeBanner.render(overflowSwitcher)}
    </div>
  );
};
