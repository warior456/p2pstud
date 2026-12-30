import React from 'react';
import { ShieldCheck, ShieldExclamationPoint } from 'lucide-react';

export interface PublicSwarmSafetyNoticeProps {
  hasSecret: boolean;
  theme?: 'light' | 'dark';
}

export const PublicSwarmSafetyNotice: React.FC<PublicSwarmSafetyNoticeProps> = ({
  hasSecret,
  theme = 'light',
}) => {
  if (!hasSecret) {
    if (theme === 'dark') {
      return (
        <div className="bg-amber-950/40 border border-amber-800/60 rounded-lg p-3 flex items-start gap-2.5 text-xs text-amber-200">
          <ShieldExclamationPoint className="w-4 h-4 text-amber-400 shrink-0 mt-0.5" aria-hidden="true" />
          <div className="space-y-1">
            <strong className="text-amber-300">Public Swarm Transparency &amp; Safety:</strong>
            <p className="text-[11px] text-amber-200/90 leading-relaxed">
              Joining without a passphrase connects you to the open campus swarm.
            </p>
            <ul className="list-disc list-inside space-y-0.5 text-[11px] text-amber-300/80">
              <li>Background auto-fill of unvetted files is <strong>disabled</strong> to protect your storage.</li>
              <li>Direct P2P discloses your public IP address to peers unless <strong>Stealth / Privacy Shield</strong> is enabled.</li>
              <li>You are solely responsible for materials you choose to share under local copyright and honor codes.</li>
            </ul>
          </div>
        </div>
      );
    }

    return (
      <div className="bg-amber-50 border border-amber-200 rounded-lg p-3 flex items-start gap-2.5 text-xs text-amber-900">
        <ShieldExclamationPoint className="w-4 h-4 text-amber-600 shrink-0 mt-0.5" aria-hidden="true" />
        <div className="space-y-1">
          <strong className="text-amber-950">Public Swarm Transparency &amp; Safety:</strong>
          <p className="text-[11px] text-amber-800 leading-relaxed">
            Leaving the passphrase blank connects you to the open campus swarm.
          </p>
          <ul className="list-disc list-inside space-y-0.5 text-[11px] text-amber-800/90">
            <li>Background auto-fill of unvetted files is <strong>disabled</strong> to protect your storage.</li>
            <li>Direct P2P discloses your public IP address to peers unless <strong>Stealth / Privacy Shield</strong> is enabled.</li>
            <li>You are solely responsible for materials you choose to share under local copyright and honor codes.</li>
          </ul>
        </div>
      </div>
    );
  }

  if (theme === 'dark') {
    return (
      <div className="bg-emerald-950/40 border border-emerald-800/60 rounded-lg p-2.5 flex items-start gap-2 text-xs text-emerald-200">
        <ShieldCheck className="w-4 h-4 text-emerald-400 shrink-0 mt-0.5" aria-hidden="true" />
        <span>
          <strong>Private Cohort Swarm:</strong> Only classmates with this exact passphrase can discover your network and exchange files.
        </span>
      </div>
    );
  }

  return (
    <div className="bg-emerald-50 border border-emerald-200 rounded-lg p-2.5 flex items-start gap-2 text-xs text-emerald-900">
      <ShieldCheck className="w-4 h-4 text-emerald-600 shrink-0 mt-0.5" aria-hidden="true" />
      <span>
        <strong>Private Cohort Swarm:</strong> Only classmates with this exact passphrase can discover your network and exchange files.
      </span>
    </div>
  );
};
