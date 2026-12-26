export type SettingsSectionId =
  | 'storage-cache'
  | 'bandwidth-battery'
  | 'network-peers'
  | 'workspaces'
  | 'system-backups';

export interface SettingsSectionMeta {
  id: SettingsSectionId;
  label: string;
  description: string;
}

export interface SettingsCardMeta {
  id: string;
  sectionId: SettingsSectionId;
  title: string;
  keywords: string;
}

export const SETTINGS_SECTIONS: readonly SettingsSectionMeta[] = [
  {
    id: 'storage-cache',
    label: 'Storage & Cache',
    description: 'Disk quota, storage location, SQLite WAL maintenance, and local blocklist.',
  },
  {
    id: 'bandwidth-battery',
    label: 'Bandwidth & Battery',
    description: 'Live swarm throughput, upload caps, battery behaviour, and metered network guards.',
  },
  {
    id: 'network-peers',
    label: 'Network & Peers',
    description: 'Wi-Fi stealth profiles, Connection Doctor, swarm identity, peers, and relay.',
  },
  {
    id: 'workspaces',
    label: 'Workspaces',
    description: 'Join or create private swarms with a passphrase, switch isolated workspaces, and transfer seedable files.',
  },
  {
    id: 'system-backups',
    label: 'System & Backups',
    description: 'System boot startup, software updates, and encrypted workspace backup/restore.',
  },
] as const;

export const SETTINGS_CARDS: readonly SettingsCardMeta[] = [
  // Storage & Cache
  {
    id: 'cache-allocation',
    sectionId: 'storage-cache',
    title: 'Host-to-Play Cache Allocation',
    keywords:
      'cache quota limit disk space storage slider full mirror mode lru eviction auto-seed public swarm zero-trust guard purge unpinned open data folder',
  },
  {
    id: 'cache-location',
    sectionId: 'storage-cache',
    title: 'Cache Storage Location',
    keywords:
      'cache storage location path directory folder external ssd secondary drive choose reset default',
  },
  {
    id: 'database-storage',
    sectionId: 'storage-cache',
    title: 'Database & Journal Storage',
    keywords:
      'database journal storage sqlite wal flush optimize footprint metadata checkpoint',
  },
  {
    id: 'blocked-content',
    sectionId: 'storage-cache',
    title: 'Locally Blocked Content',
    keywords:
      'locally blocked content blocklist hashes unblock purge safety malware quarantine',
  },

  // Bandwidth & Battery
  {
    id: 'live-bandwidth',
    sectionId: 'bandwidth-battery',
    title: 'Live Swarm Bandwidth',
    keywords:
      'live swarm bandwidth throughput upload seeding download fetch rate monitoring seeking peers offline',
  },
  {
    id: 'bandwidth-controls',
    sectionId: 'bandwidth-battery',
    title: 'Bandwidth & Battery Defense Controls',
    keywords:
      'bandwidth speed cap throttle seeding battery behaviour pause eco normal mobile hotspots metered cellular wifi eduroam',
  },

  // Network & Peers
  {
    id: 'wifi-profile',
    sectionId: 'network-peers',
    title: 'Current Wi-Fi Profile',
    keywords:
      'current wifi wi-fi profile ssid connection doctor diagnostics stealth trusted lecture throttle',
  },
  {
    id: 'network-profiles',
    sectionId: 'network-peers',
    title: 'Network Profiles & Campus Stealth',
    keywords:
      'network profiles campus stealth override mode auto-detect privacy shield force trusted configured ssid rules eduroam wifi',
  },
  {
    id: 'swarm-identity',
    sectionId: 'network-peers',
    title: 'Your Swarm Identity',
    keywords:
      'swarm identity public node id complete node ticket socket address copy share mesh',
  },
  {
    id: 'swarm-rendezvous',
    sectionId: 'network-peers',
    title: 'Automated Swarm Rendezvous',
    keywords:
      'automated swarm rendezvous discovery peers topic broadcast https port 443 firewall',
  },
  {
    id: 'connect-peer',
    sectionId: 'network-peers',
    title: 'Connect Remote Peer / Anchor Node',
    keywords:
      'connect remote peer anchor node bootstrap ticket node id relay url link',
  },
  {
    id: 'active-peers',
    sectionId: 'network-peers',
    title: 'Active Swarm Peers',
    keywords:
      'active swarm peers connected list refresh latency syncing',
  },
  {
    id: 'swarm-relay',
    sectionId: 'network-peers',
    title: 'Encrypted Swarm Relay',
    keywords:
      'encrypted swarm relay server url tls 443 western europe eu iroh fallback tunnel',
  },

  // Workspaces
  {
    id: 'network-secret',
    sectionId: 'workspaces',
    title: 'P2P Network Passphrase / Swarm Secret',
    keywords:
      'p2p network passphrase swarm secret private cohort isolate password join create workspace',
  },
  {
    id: 'workspaces-manager',
    sectionId: 'workspaces',
    title: 'Network Databases & Workspaces',
    keywords:
      'workspaces network databases isolated switch transfer seedable files clear delete refresh background sync simultaneous multi-workspace',
  },

  // System & Backups
  {
    id: 'system-startup',
    sectionId: 'system-backups',
    title: 'System Startup',
    keywords:
      'system startup start on system boot autostart launch background windows linux macos',
  },
  {
    id: 'software-updates',
    sectionId: 'system-backups',
    title: 'Software Updates',
    keywords:
      'software updates version check download installer restart swarm median',
  },
  {
    id: 'export-backup',
    sectionId: 'system-backups',
    title: 'Export Workspace Backup',
    keywords:
      'export workspace backup zip archive identity key ed25519 iroh_secret p2pstud.db',
  },
  {
    id: 'restore-backup',
    sectionId: 'system-backups',
    title: 'Restore Workspace Backup',
    keywords:
      'restore workspace backup zip archive import recover',
  },
] as const;

export function matchesSettingsCard(card: SettingsCardMeta, query: string): boolean {
  const normalized = query.trim().toLowerCase();
  if (!normalized) return true;
  const haystack = `${card.title} ${card.keywords}`.toLowerCase();
  return normalized.split(/\s+/).every((token) => haystack.includes(token));
}
