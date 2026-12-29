import React, { useEffect, useState } from 'react';
import { KeyRound, ShieldCheck, ShieldExclamationPoint, Info } from 'lucide-react';
import { FormField } from '../ui';

interface CredentialsStepProps {
  initialValue?: string;
  onComplete: (passphrase: string) => void;
  onBack?: () => void;
  onEdit?: (value: string) => void;
}

export function CredentialsStep({
  initialValue = '',
  onComplete,
  onBack,
  onEdit,
}: CredentialsStepProps) {
  const [passphrase, setPassphrase] = useState(initialValue);
  const [hasEdited, setHasEdited] = useState(false);
  const [showPassphrase, setShowPassphrase] = useState(false);

  useEffect(() => {
    if (!hasEdited) {
      setPassphrase(initialValue);
    }
  }, [initialValue, hasEdited]);

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    onComplete(passphrase.trim());
  };

  return (
    <form onSubmit={handleSubmit} className="space-y-6">
      <div className="text-center space-y-2">
        <div className="w-12 h-12 bg-blue-500/10 text-blue-400 rounded-xl flex items-center justify-center mx-auto border border-blue-500/20">
          <KeyRound className="w-6 h-6" />
        </div>
        <h2 className="text-lg font-semibold text-slate-100">Study Group Passphrase</h2>
        <p className="text-xs text-slate-400 max-w-sm mx-auto">
          This shared secret cryptographically isolates your study group's network. class members using the same passphrase automatically discover and share notes with each other.
        </p>
      </div>

      <div className="space-y-2">
        <FormField
          label="Passphrase / Network Secret"
          labelClassName="block text-xs font-medium text-slate-300"
          className="space-y-2"
        >
          {(controlProps) => (
            <div className="relative">
              <input
                {...controlProps}
                type={showPassphrase ? 'text' : 'password'}
                value={passphrase}
                onChange={(e) => {
                  setHasEdited(true);
                  setPassphrase(e.target.value);
                  onEdit?.(e.target.value);
                }}
                placeholder="e.g. compsci-2026-fall (leave blank for public swarm)"
                className="w-full bg-slate-800 border border-slate-700 rounded-lg px-3 py-2 pr-16 text-sm text-slate-200 placeholder-slate-500 focus:border-blue-500 transition"
                autoFocus
              />
              <button
                type="button"
                onClick={() => setShowPassphrase((v) => !v)}
                className="target-min absolute right-2 top-1/2 -translate-y-1/2 px-1.5 text-[11px] text-slate-400 hover:text-slate-200 rounded"
              >
                {showPassphrase ? 'Hide' : 'Show'}
              </button>
            </div>
          )}
        </FormField>
        <div className="bg-slate-800/60 border border-slate-700/60 rounded-lg p-2.5 flex items-start gap-2 text-xs text-slate-400">
          <Info className="w-4 h-4 text-blue-400 shrink-0 mt-0.5" />
          <span>
            <strong>Standalone P2P Mode:</strong> If your university has not set up a central authentication server or campus email OTP, standalone mode works out-of-the-box without any external dependencies.
          </span>
        </div>

        {!passphrase.trim() ? (
          <div className="bg-amber-950/40 border border-amber-800/60 rounded-lg p-3 flex items-start gap-2.5 text-xs text-amber-200">
            <ShieldExclamationPoint className="w-4 h-4 text-amber-400 shrink-0 mt-0.5" />
            <div className="space-y-1">
              <strong className="text-amber-300">Public Swarm Transparency & Safety:</strong>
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
        ) : (
          <div className="bg-emerald-950/40 border border-emerald-800/60 rounded-lg p-2.5 flex items-start gap-2 text-xs text-emerald-200">
            <ShieldCheck className="w-4 h-4 text-emerald-400 shrink-0 mt-0.5" />
            <span>
              <strong>Private Cohort Swarm:</strong> Only classmates with this exact passphrase can discover your network and exchange files.
            </span>
          </div>
        )}
      </div>

      <div className="flex items-center justify-between pt-4 border-t border-slate-800">
        {onBack ? (
          <button
            type="button"
            onClick={onBack}
            className="px-4 py-2 text-xs text-slate-400 hover:text-slate-200 transition"
          >
            Back
          </button>
        ) : <div />}
        <button
          type="submit"
          className="px-5 py-2 bg-blue-600 hover:bg-blue-500 text-white rounded-lg text-xs font-medium transition flex items-center gap-1.5 shadow-sm"
        >
          <span>Continue</span>
          <ShieldCheck className="w-4 h-4" />
        </button>
      </div>
    </form>
  );
}

