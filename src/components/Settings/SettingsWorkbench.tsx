import React, { useState, useMemo, useRef, useEffect, useCallback } from 'react';
import { Search, Sparkles, X } from 'lucide-react';
import { StorageStats } from '../../types';
import { IconButton } from '../ui';
import {
  SETTINGS_SECTIONS,
  SETTINGS_CARDS,
  matchesSettingsCard,
  type SettingsSectionId,
} from './settingsRegistry';
import {
  CacheAllocationCard,
  CacheLocationCard,
  DatabaseStorageCard,
  BlockedContentCard,
  SystemStartupCard,
} from './StorageCards';
import { LiveBandwidthCard, BandwidthControlsCard } from './BandwidthSettings';
import {
  useNetworkSettingsData,
  WifiProfileCard,
  NetworkProfilesCard,
  SwarmIdentityCard,
  SwarmRendezvousCard,
  ConnectPeerCard,
  ActivePeersCard,
  NetworkSecretCard,
  SwarmRelayCard,
  WorkspacesCard,
} from './NetworkSettings';
import { SoftwareUpdatesCard, ExportBackupCard, RestoreBackupCard } from './BackupSettings';

export interface SettingsWorkbenchProps {
  stats: StorageStats | null;
  onStatsUpdated?: () => void;
  onBackToFiles: () => void;
  onRerunOnboarding: () => void;
  targetSection?: SettingsSectionId;
  /** Optional card element ID (e.g. 'swarm-relay') to scroll directly to after switching to targetSection. */
  targetCardId?: string | null;
  targetSectionNonce?: number;
  hasActiveTransfer?: boolean;
}

export const SettingsWorkbench: React.FC<SettingsWorkbenchProps> = ({
  stats,
  onStatsUpdated,
  onBackToFiles,
  onRerunOnboarding,
  targetSection = 'storage-cache',
  targetCardId = null,
  targetSectionNonce = 0,
  hasActiveTransfer = false,
}) => {
  const [searchQuery, setSearchQuery] = useState<string>('');
  const [activeSection, setActiveSection] = useState<SettingsSectionId>(targetSection);

  const scrollContainerRef = useRef<HTMLDivElement>(null);
  const sectionRefs = useRef<Partial<Record<SettingsSectionId, HTMLElement | null>>>({});
  const pendingSectionRef = useRef<SettingsSectionId | null>(null);
  const pendingCardIdRef = useRef<string | null>(null);
  const searchQueryRef = useRef<string>(searchQuery);
  searchQueryRef.current = searchQuery;

  const handleSearchQueryChange = useCallback((value: string) => {
    pendingSectionRef.current = null;
    pendingCardIdRef.current = null;
    setSearchQuery(value);
  }, []);

  // Single shared network/workspaces state instance for both Network & Peers and Workspaces sections
  const networkData = useNetworkSettingsData({
    pollDynamic: activeSection === 'network-peers',
    hasActiveTransfer,
  });

  const matchingCardIds = useMemo(() => {
    const matched = new Set<string>();
    for (const card of SETTINGS_CARDS) {
      if (matchesSettingsCard(card, searchQuery)) {
        matched.add(card.id);
      }
    }
    return matched;
  }, [searchQuery]);

  const sectionMatchCounts = useMemo(() => {
    const counts: Record<SettingsSectionId, number> = {
      'storage-cache': 0,
      'bandwidth-battery': 0,
      'network-peers': 0,
      workspaces: 0,
      'system-backups': 0,
    };
    for (const card of SETTINGS_CARDS) {
      if (matchingCardIds.has(card.id)) {
        counts[card.sectionId] += 1;
      }
    }
    return counts;
  }, [matchingCardIds]);

  const visibleSections = useMemo(
    () => SETTINGS_SECTIONS.filter((section) => sectionMatchCounts[section.id] > 0),
    [sectionMatchCounts]
  );

  // Keep activeSection valid when filtering narrows visible sections
  useEffect(() => {
    if (visibleSections.length > 0 && !visibleSections.some((s) => s.id === activeSection)) {
      setActiveSection(visibleSections[0].id);
    }
  }, [visibleSections, activeSection]);

  const scrollToSection = useCallback((sectionId: SettingsSectionId, cardId?: string | null) => {
    pendingSectionRef.current = null;
    pendingCardIdRef.current = null;
    setActiveSection(sectionId);
    const cardEl = cardId ? document.getElementById(cardId) : null;
    const el = cardEl ?? sectionRefs.current[sectionId];
    if (el && typeof el.scrollIntoView === 'function') {
      const reduceMotion =
        typeof window !== 'undefined' &&
        (document.documentElement.getAttribute('data-reduce-motion') === 'true' ||
          window.matchMedia?.('(prefers-reduced-motion: reduce)').matches);
      el.scrollIntoView({ behavior: reduceMotion ? 'auto' : 'smooth', block: 'start' });
    }
  }, []);

  // Respond to external section/card jump requests (e.g. TelemetryBar or OfflineBanner -> swarm-relay)
  useEffect(() => {
    if (targetSectionNonce > 0) {
      if (searchQueryRef.current === '' && sectionRefs.current[targetSection]) {
        scrollToSection(targetSection, targetCardId);
      } else {
        pendingSectionRef.current = targetSection;
        pendingCardIdRef.current = targetCardId ?? null;
        if (searchQueryRef.current !== '') {
          setSearchQuery('');
        }
      }
    } else if (targetSection !== 'storage-cache' || targetCardId) {
      if (searchQueryRef.current === '' && sectionRefs.current[targetSection]) {
        scrollToSection(targetSection, targetCardId);
      } else {
        pendingSectionRef.current = targetSection;
        pendingCardIdRef.current = targetCardId ?? null;
      }
    }
  }, [targetSection, targetCardId, targetSectionNonce, scrollToSection]);

  // Flush any pending section/card jump once searchQuery clears and the target section mounts
  useEffect(() => {
    const pending = pendingSectionRef.current;
    if (pending && searchQuery === '' && sectionRefs.current[pending]) {
      const cardId = pendingCardIdRef.current;
      pendingSectionRef.current = null;
      pendingCardIdRef.current = null;
      scrollToSection(pending, cardId);
    }
  }, [visibleSections, searchQuery, scrollToSection]);

  // Scroll-spy synchronization
  useEffect(() => {
    const container = scrollContainerRef.current;
    if (!container) return;

    const handleScroll = () => {
      const containerTop = container.getBoundingClientRect().top;
      let current: SettingsSectionId | null = null;
      for (const section of visibleSections) {
        const el = sectionRefs.current[section.id];
        if (!el) continue;
        const offsetTop = el.getBoundingClientRect().top - containerTop;
        if (offsetTop <= 96) {
          current = section.id;
        }
      }
      if (current) {
        setActiveSection(current);
      } else if (visibleSections.length > 0) {
        setActiveSection(visibleSections[0].id);
      }
    };

    container.addEventListener('scroll', handleScroll, { passive: true });
    return () => container.removeEventListener('scroll', handleScroll);
  }, [visibleSections]);

  const renderCard = (cardId: string) => {
    switch (cardId) {
      case 'cache-allocation':
        return <CacheAllocationCard key={cardId} stats={stats} onStatsUpdated={onStatsUpdated} />;
      case 'cache-location':
        return <CacheLocationCard key={cardId} />;
      case 'database-storage':
        return <DatabaseStorageCard key={cardId} stats={stats} onStatsUpdated={onStatsUpdated} />;
      case 'blocked-content':
        return <BlockedContentCard key={cardId} />;
      case 'live-bandwidth':
        return <LiveBandwidthCard key={cardId} stats={stats} />;
      case 'bandwidth-controls':
        return <BandwidthControlsCard key={cardId} />;
      case 'wifi-profile':
        return <WifiProfileCard key={cardId} data={networkData} />;
      case 'network-profiles':
        return <NetworkProfilesCard key={cardId} data={networkData} />;
      case 'swarm-identity':
        return <SwarmIdentityCard key={cardId} data={networkData} />;
      case 'swarm-rendezvous':
        return <SwarmRendezvousCard key={cardId} data={networkData} />;
      case 'connect-peer':
        return <ConnectPeerCard key={cardId} data={networkData} />;
      case 'active-peers':
        return <ActivePeersCard key={cardId} data={networkData} />;
      case 'network-secret':
        return <NetworkSecretCard key={cardId} data={networkData} />;
      case 'swarm-relay':
        return <SwarmRelayCard key={cardId} data={networkData} />;
      case 'workspaces-manager':
        return <WorkspacesCard key={cardId} data={networkData} />;
      case 'system-startup':
        return <SystemStartupCard key={cardId} />;
      case 'software-updates':
        return <SoftwareUpdatesCard key={cardId} />;
      case 'export-backup':
        return <ExportBackupCard key={cardId} />;
      case 'restore-backup':
        return <RestoreBackupCard key={cardId} />;
      default:
        return null;
    }
  };

  const hasSearch = searchQuery.trim().length > 0;

  return (
    <div ref={scrollContainerRef} className="flex-1 bg-[#F8FAFC] overflow-y-auto px-4 sm:px-8 py-6">
      <div className="max-w-5xl mx-auto">
        {/* Application Settings Header */}
        <div className="flex flex-wrap items-start justify-between gap-4 mb-6">
          <div>
            <h2 className="text-xl font-bold text-slate-900">Application Settings</h2>
            <p className="text-sm text-slate-500 mt-0.5">
              Configure cache, stealth network rules, diagnostics, and backups.
            </p>
          </div>
          <div className="flex flex-wrap items-center gap-3">
            <button
              type="button"
              onClick={onRerunOnboarding}
              className="inline-flex items-center gap-1.5 px-3.5 py-1.5 text-xs font-medium text-blue-600 bg-white border border-blue-200 rounded-lg hover:bg-blue-50 transition cursor-pointer shadow-2xs"
              title="Run the initial setup wizard again"
            >
              <Sparkles className="w-3.5 h-3.5 text-blue-600" aria-hidden="true" />
              Re-run Onboarding
            </button>
            <button
              type="button"
              onClick={onBackToFiles}
              className="text-xs font-medium text-blue-600 hover:text-blue-700 hover:underline transition cursor-pointer"
            >
              ← Back to Files
            </button>
          </div>
        </div>

        {/* Two-Pane Settings Layout */}
        <div className="flex flex-col md:flex-row items-start gap-6 md:gap-8">
          {/* Sticky Left Section Rail */}
          <aside className="w-full md:w-56 shrink-0 md:sticky md:top-0 space-y-3" aria-label="Settings navigation">
            {/* Search Settings Input */}
            <div className="relative">
              <Search
                className="w-4 h-4 text-slate-400 absolute left-3 top-1/2 -translate-y-1/2 pointer-events-none"
                aria-hidden="true"
              />
              <input
                type="text"
                aria-label="Search settings"
                value={searchQuery}
                onChange={(e) => handleSearchQueryChange(e.target.value)}
                placeholder="Search settings..."
                className="w-full pl-9 pr-8 py-2 text-xs bg-white border border-slate-200 rounded-lg text-slate-700 placeholder-slate-400 focus:border-blue-500 shadow-xs transition"
              />
              {hasSearch && (
                <IconButton
                  label="Clear settings search"
                  title="Clear search"
                  onClick={() => handleSearchQueryChange('')}
                  className="absolute right-1.5 top-1/2 -translate-y-1/2 p-1 text-slate-400 hover:text-slate-600 rounded cursor-pointer"
                >
                  <X className="w-3.5 h-3.5" />
                </IconButton>
              )}
            </div>

            {/* Vertical Section Anchor Rail */}
            <nav aria-label="Settings sections" className="flex md:flex-col gap-1 overflow-x-auto md:overflow-visible pb-1 md:pb-0">
              {SETTINGS_SECTIONS.map((section) => {
                const count = sectionMatchCounts[section.id];
                const isActive = activeSection === section.id && count > 0;
                const isDisabled = count === 0;
                return (
                  <button
                    key={section.id}
                    type="button"
                    disabled={isDisabled}
                    aria-current={isActive ? 'location' : undefined}
                    onClick={() => scrollToSection(section.id)}
                    className={`flex items-center justify-between gap-2 text-left px-3 py-2 text-sm rounded-lg transition whitespace-nowrap md:whitespace-normal shrink-0 md:w-full cursor-pointer disabled:opacity-45 disabled:cursor-not-allowed ${
                      isActive
                        ? 'font-medium text-blue-600 bg-blue-50 border border-blue-200/70'
                        : 'text-slate-600 border border-transparent hover:bg-white hover:text-slate-900'
                    }`}
                  >
                    <span className="truncate">{section.label}</span>
                    {hasSearch && count > 0 && (
                      <span className="text-[10px] font-mono bg-blue-100 text-blue-700 px-1.5 py-0.5 rounded-full shrink-0">
                        {count}
                      </span>
                    )}
                  </button>
                );
              })}
            </nav>
          </aside>

          {/* Right Scrollable Settings Stream */}
          <div className="flex-1 min-w-0 w-full space-y-8 pb-12">
            {visibleSections.length === 0 ? (
              <div className="bg-white border border-slate-200 rounded-xl p-10 text-center shadow-xs">
                <div className="w-10 h-10 rounded-full bg-slate-100 text-slate-400 flex items-center justify-center mx-auto mb-3">
                  <Search className="w-5 h-5" aria-hidden="true" />
                </div>
                <h3 className="text-sm font-semibold text-slate-900">No matching settings</h3>
                <p className="text-xs text-slate-500 mt-1 max-w-sm mx-auto leading-relaxed">
                  No settings matched &ldquo;{searchQuery.trim()}&rdquo;. Try another keyword or clear your search filter.
                </p>
                <button
                  type="button"
                  onClick={() => handleSearchQueryChange('')}
                  className="mt-4 inline-flex items-center gap-1.5 px-3.5 py-1.5 text-xs font-semibold text-blue-600 bg-blue-50 border border-blue-200 rounded-lg hover:bg-blue-100 transition cursor-pointer"
                >
                  Clear search
                </button>
              </div>
            ) : (
              visibleSections.map((section) => {
                const cardsInSection = SETTINGS_CARDS.filter(
                  (c) => c.sectionId === section.id && matchingCardIds.has(c.id)
                );
                return (
                  <section
                    key={section.id}
                    id={section.id}
                    ref={(el) => {
                      sectionRefs.current[section.id] = el;
                    }}
                    aria-labelledby={`${section.id}-heading`}
                    onFocus={() => setActiveSection(section.id)}
                    className="space-y-4 scroll-mt-4"
                  >
                    <div className="flex items-center justify-between gap-2">
                      <h2 id={`${section.id}-heading`} className="text-base font-bold text-slate-900">
                        {section.label}
                      </h2>
                    </div>
                    <div className="space-y-4">{cardsInSection.map((card) => renderCard(card.id))}</div>
                  </section>
                );
              })
            )}
          </div>
        </div>
      </div>
    </div>
  );
};
