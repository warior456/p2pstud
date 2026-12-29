import { useEffect, useRef, useState } from 'react';
import { WifiOff, TriangleExclamationPoint, RefreshCw } from 'lucide-react';
import { invoke } from '@tauri-apps/api/core';
import { StatusBanner } from './ui';

interface OfflineBannerProps {
  isOnline: boolean;
  relayConnected?: boolean;
  disconnectReason?: 'no_internet' | 'relay_unreachable' | null;
  relayUrl?: string | null;
  onOpenSettings?: () => void;
  extraActions?: React.ReactNode;
}

export function OfflineBanner({
  isOnline,
  disconnectReason,
  relayUrl,
  onOpenSettings,
  extraActions,
}: OfflineBannerProps) {
  const [reconnecting, setReconnecting] = useState(false);
  const [retryError, setRetryError] = useState<string | null>(null);
  const reconnectTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const mountedRef = useRef(true);
  const isOnlineRef = useRef(isOnline);
  const attemptIdRef = useRef(0);

  useEffect(() => {
    isOnlineRef.current = isOnline;
    if (isOnline) {
      attemptIdRef.current += 1;
      setRetryError(null);
      setReconnecting(false);
      if (reconnectTimerRef.current !== null) {
        clearTimeout(reconnectTimerRef.current);
        reconnectTimerRef.current = null;
      }
    }
  }, [isOnline]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      attemptIdRef.current += 1;
      if (reconnectTimerRef.current !== null) {
        clearTimeout(reconnectTimerRef.current);
        reconnectTimerRef.current = null;
      }
    };
  }, []);

  if (isOnline) return null;

  const handleRetry = async () => {
    if (reconnectTimerRef.current !== null) {
      clearTimeout(reconnectTimerRef.current);
      reconnectTimerRef.current = null;
    }
    const attemptId = ++attemptIdRef.current;
    setReconnecting(true);
    setRetryError(null);
    try {
      await invoke('reconnect_swarm');
      if (!mountedRef.current || isOnlineRef.current || attemptIdRef.current !== attemptId) {
        return;
      }
      reconnectTimerRef.current = setTimeout(() => {
        reconnectTimerRef.current = null;
        if (mountedRef.current && attemptIdRef.current === attemptId) {
          setReconnecting(false);
        }
      }, 1200);
    } catch (e) {
      console.warn('Reconnect failed:', e);
      if (!mountedRef.current || isOnlineRef.current || attemptIdRef.current !== attemptId) {
        return;
      }
      setReconnecting(false);
      setRetryError('Reconnection failed. Check your network connection or relay settings and try again.');
    }
  };

  const isRelayIssue = disconnectReason === 'relay_unreachable';
  const showErrorTone = isRelayIssue || Boolean(retryError);

  return (
    <StatusBanner
      urgency={showErrorTone ? 'assertive' : 'polite'}
      className={`border-b px-4 py-2.5 flex flex-wrap items-center justify-between gap-2 text-xs shadow-2xs transition-all ${
        showErrorTone
          ? 'bg-rose-50 border-rose-200 text-rose-950'
          : 'bg-amber-50 border-amber-200 text-amber-950'
      }`}
    >
      <div className="flex items-center gap-2.5 font-medium min-w-0">
        {showErrorTone ? (
          <TriangleExclamationPoint className="w-4 h-4 text-rose-600 shrink-0" />
        ) : (
          <WifiOff className="w-4 h-4 text-amber-600 shrink-0" />
        )}
        <div className="min-w-0">
          <div className="truncate">
            <span className="font-bold">
              {isRelayIssue
                ? 'P2P Swarm Disconnected (Relay Unreachable)'
                : '📡 Offline — viewing cached files only'}
            </span>
            <span className="ml-1.5 opacity-90 hidden sm:inline">
              {isRelayIssue
                ? `Cannot reach relay server ${relayUrl ? `(${relayUrl})` : ''}. Port 443 may be blocked or network has no route.`
                : 'Viewing cached files only. Reconnecting when network restores.'}
            </span>
          </div>
          {retryError && (
            <p className="text-rose-700 font-medium mt-0.5">{retryError}</p>
          )}
        </div>
      </div>
      <div className="flex items-center gap-2 shrink-0">
        {onOpenSettings && (
          <button
            onClick={onOpenSettings}
            className="px-2 py-1 text-xs text-gray-700 hover:text-gray-900 hover:bg-black/5 rounded transition cursor-pointer font-medium"
          >
            Relay Settings
          </button>
        )}
        <button
          onClick={handleRetry}
          disabled={reconnecting}
          className={`flex items-center gap-1.5 px-3 py-1 rounded text-xs font-semibold transition cursor-pointer shadow-2xs ${
            showErrorTone
              ? 'bg-rose-100 hover:bg-rose-200 text-rose-900 border border-rose-300'
              : 'bg-amber-100 hover:bg-amber-200 text-amber-900 border border-amber-300'
          }`}
        >
          <RefreshCw
            className={`w-3.5 h-3.5 ${
              reconnecting
                ? 'animate-spin ' + (showErrorTone ? 'text-rose-700' : 'text-amber-700')
                : showErrorTone
                ? 'text-rose-700'
                : 'text-amber-700'
            }`}
          />
          <span>{reconnecting ? 'Reconnecting...' : 'Retry Connection'}</span>
        </button>
        {extraActions}
      </div>
    </StatusBanner>
  );
}
