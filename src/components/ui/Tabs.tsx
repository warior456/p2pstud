import React, { useId, useRef } from 'react';

export interface TabItem<T extends string = string> {
  id: T;
  label: string;
}

export interface TabsProps<T extends string = string> {
  /** Ordered list of tabs. */
  tabs: readonly TabItem<T>[];
  /** Currently active tab ID. */
  activeTab: T;
  /** Called when the active tab changes via click or keyboard navigation. */
  onChange: (id: T) => void;
  /** Accessible label for the tablist container. */
  ariaLabel: string;
  /** Optional className for the outer wrapper. */
  className?: string;
  /** ClassName for the role="tablist" element. */
  listClassName?: string;
  /** ClassName for each role="tab" button (string or function of active state). */
  tabClassName?: string | ((isActive: boolean, tab: TabItem<T>) => string);
  /** ClassName for the role="tabpanel" element. */
  panelClassName?: string;
  /** Optional custom renderer for the inner contents of each tab button. */
  renderTab?: (tab: TabItem<T>, isActive: boolean) => React.ReactNode;
  /** Active tab panel content. */
  children: React.ReactNode;
}

export function Tabs<T extends string = string>({
  tabs,
  activeTab,
  onChange,
  ariaLabel,
  className,
  listClassName = 'flex gap-1',
  tabClassName,
  panelClassName,
  renderTab,
  children,
}: TabsProps<T>): React.ReactElement {
  const baseId = useId();
  const tabRefs = useRef<Record<string, HTMLButtonElement | null>>({});

  const getTabId = (id: T) => `${baseId}-tab-${id}`;
  const getPanelId = (id: T) => `${baseId}-panel-${id}`;

  const handleKeyDown = (e: React.KeyboardEvent<HTMLButtonElement>, currentIndex: number) => {
    if (tabs.length === 0) return;

    let nextIndex: number | null = null;
    if (e.key === 'ArrowRight') {
      nextIndex = (currentIndex + 1) % tabs.length;
    } else if (e.key === 'ArrowLeft') {
      nextIndex = (currentIndex - 1 + tabs.length) % tabs.length;
    } else if (e.key === 'Home') {
      nextIndex = 0;
    } else if (e.key === 'End') {
      nextIndex = tabs.length - 1;
    }

    if (nextIndex !== null) {
      e.preventDefault();
      const nextTab = tabs[nextIndex];
      if (nextTab) {
        onChange(nextTab.id);
        tabRefs.current[nextTab.id]?.focus();
      }
    }
  };

  return (
    <div className={className}>
      <div
        role="tablist"
        aria-label={ariaLabel}
        aria-orientation="horizontal"
        className={listClassName}
      >
        {tabs.map((tab, index) => {
          const isActive = activeTab === tab.id;
          const resolvedTabClass =
            typeof tabClassName === 'function' ? tabClassName(isActive, tab) : tabClassName;

          return (
            <button
              key={tab.id}
              ref={(el) => {
                tabRefs.current[tab.id] = el;
              }}
              type="button"
              role="tab"
              id={getTabId(tab.id)}
              aria-selected={isActive}
              aria-controls={getPanelId(tab.id)}
              tabIndex={isActive ? 0 : -1}
              onClick={() => onChange(tab.id)}
              onKeyDown={(e) => handleKeyDown(e, index)}
              className={resolvedTabClass}
            >
              {renderTab ? renderTab(tab, isActive) : tab.label}
            </button>
          );
        })}
      </div>

      <div
        role="tabpanel"
        id={getPanelId(activeTab)}
        aria-labelledby={getTabId(activeTab)}
        className={panelClassName}
      >
        {children}
      </div>
    </div>
  );
}
