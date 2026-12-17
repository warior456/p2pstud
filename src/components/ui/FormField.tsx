import React, { useId } from 'react';

export interface FormFieldControlProps {
  id: string;
  'aria-describedby'?: string;
}

export interface FormFieldProps {
  /** Required accessible label text associated with the form control via htmlFor/id (WCAG H44). */
  label: string;
  /** Optional explicit id override; defaults to a stable React 18 useId() value. */
  id?: string;
  /** When true, hides the label visually with sr-only while keeping it accessible to assistive technology. */
  visuallyHiddenLabel?: boolean;
  /** Optional decorative icon displayed beside the visible label text. */
  labelIcon?: React.ReactNode;
  /** Optional content rendered on the right side of the label row (e.g. current slider value). */
  labelRight?: React.ReactNode;
  /** Optional helper or instructional text linked to the control via aria-describedby. */
  description?: React.ReactNode;
  /** Controls whether helper text renders above or below the control (defaults to 'below'). */
  descriptionPosition?: 'above' | 'below';
  /** Optional wrapper container className. */
  className?: string;
  /** Optional className applied to the visible <label> element. */
  labelClassName?: string;
  /** Optional className applied to the description <p> element. */
  descriptionClassName?: string;
  /** Render prop receiving { id, 'aria-describedby' } to spread onto the form control. */
  children: (controlProps: FormFieldControlProps) => React.ReactNode;
}

export const FormField: React.FC<FormFieldProps> = ({
  label,
  id,
  visuallyHiddenLabel = false,
  labelIcon,
  labelRight,
  description,
  descriptionPosition = 'below',
  className,
  labelClassName = 'block text-xs font-semibold text-gray-700',
  descriptionClassName = 'text-[11px] text-gray-500 leading-relaxed',
  children,
}) => {
  const generatedId = useId();
  const fieldId = id ?? generatedId;
  const descriptionId = description ? `${fieldId}-description` : undefined;

  const controlProps: FormFieldControlProps = descriptionId
    ? { id: fieldId, 'aria-describedby': descriptionId }
    : { id: fieldId };

  const labelElement = (
    <label
      htmlFor={fieldId}
      className={visuallyHiddenLabel ? 'sr-only' : labelClassName}
    >
      {!visuallyHiddenLabel && labelIcon ? (
        <span aria-hidden="true" className="inline-flex items-center shrink-0">
          {labelIcon}
        </span>
      ) : null}
      {label}
    </label>
  );

  const descriptionElement = description ? (
    <p id={descriptionId} className={descriptionClassName}>
      {description}
    </p>
  ) : null;

  return (
    <div className={className}>
      {!visuallyHiddenLabel && labelRight ? (
        <div className="flex items-center justify-between text-xs">
          {labelElement}
          {labelRight}
        </div>
      ) : (
        labelElement
      )}
      {descriptionPosition === 'above' && descriptionElement}
      {children(controlProps)}
      {descriptionPosition === 'below' && descriptionElement}
    </div>
  );
};
