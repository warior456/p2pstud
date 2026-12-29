import React, { useState } from 'react';
import { Eye, EyeOff } from 'lucide-react';
import { FormField } from './FormField';
import { IconButton } from './IconButton';

export interface PassphraseInputProps {
  /** Required accessible label text associated with the passphrase input via FormField. */
  label: string;
  /** Optional explicit id override. */
  id?: string;
  /** Controlled input value. */
  value: string;
  /** Value change callback. */
  onChange: (value: string) => void;
  /** Optional controlled visibility state; defaults to internal uncontrolled state. */
  visible?: boolean;
  /** Optional controlled visibility change handler. */
  onVisibleChange?: (visible: boolean) => void;
  /** Optional ref forwarded to the underlying <input> element. */
  inputRef?: React.Ref<HTMLInputElement>;
  /** Accessible label when passphrase is hidden (button reveals it). */
  showLabel?: string;
  /** Accessible label when passphrase is visible (button hides it). */
  hideLabel?: string;
  /** Input placeholder text. */
  placeholder?: string;
  /** HTML autoComplete attribute. */
  autoComplete?: string;
  /** Disabled state for both input and visibility toggle. */
  disabled?: boolean;
  /** Marks the input as invalid for assistive technologies. */
  invalid?: boolean;
  /** Optional helper or live validation text linked via aria-describedby. */
  description?: React.ReactNode;
  /** Controls whether helper text renders above or below the control. */
  descriptionPosition?: 'above' | 'below';
  /** Optional wrapper container className passed to FormField. */
  className?: string;
  /** Optional className applied to the <label> element. */
  labelClassName?: string;
  /** Optional className applied to the description <p> element. */
  descriptionClassName?: string;
  /** Optional className applied to the relative input wrapper. */
  inputWrapperClassName?: string;
  /** Optional className applied to the <input> element. */
  inputClassName?: string;
  /** Optional className applied to the visibility toggle IconButton. */
  toggleButtonClassName?: string;
}

/**
 * Shared passphrase input pairing FormField with an accessible Eye/EyeOff IconButton toggle.
 */
export const PassphraseInput: React.FC<PassphraseInputProps> = ({
  label,
  id,
  value,
  onChange,
  visible,
  onVisibleChange,
  inputRef,
  showLabel = 'Show passphrase',
  hideLabel = 'Hide passphrase',
  placeholder,
  autoComplete,
  disabled = false,
  invalid = false,
  description,
  descriptionPosition = 'below',
  className,
  labelClassName = 'block text-xs font-semibold text-slate-700',
  descriptionClassName = 'text-[11px] text-slate-500',
  inputWrapperClassName = 'relative',
  inputClassName = 'w-full bg-white border border-slate-300 rounded-lg pl-3 pr-10 py-1.5 text-xs text-slate-900 placeholder-slate-400 shadow-2xs',
  toggleButtonClassName = 'absolute right-2 top-1/2 -translate-y-1/2 text-fg-icon hover:text-slate-600 rounded cursor-pointer disabled:opacity-50',
}) => {
  const [internalVisible, setInternalVisible] = useState<boolean>(false);
  const isVisible = visible !== undefined ? visible : internalVisible;

  const handleToggleVisibility = () => {
    const next = !isVisible;
    if (onVisibleChange) {
      onVisibleChange(next);
    } else {
      setInternalVisible(next);
    }
  };

  return (
    <FormField
      label={label}
      id={id}
      className={className}
      labelClassName={labelClassName}
      description={description}
      descriptionPosition={descriptionPosition}
      descriptionClassName={descriptionClassName}
    >
      {(controlProps) => (
        <div className={inputWrapperClassName}>
          <input
            {...controlProps}
            ref={inputRef}
            type={isVisible ? 'text' : 'password'}
            autoComplete={autoComplete}
            value={value}
            onChange={(e) => onChange(e.target.value)}
            placeholder={placeholder}
            disabled={disabled}
            aria-invalid={invalid || undefined}
            className={inputClassName}
          />
          <IconButton
            label={isVisible ? hideLabel : showLabel}
            title
            disabled={disabled}
            aria-pressed={isVisible}
            onClick={handleToggleVisibility}
            className={toggleButtonClassName}
          >
            {isVisible ? <EyeOff className="w-4 h-4" /> : <Eye className="w-4 h-4" />}
          </IconButton>
        </div>
      )}
    </FormField>
  );
};
