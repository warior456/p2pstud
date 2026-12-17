import React, { useId } from 'react';

export interface FieldsetGroupProps {
  /** Required group legend text rendered inside semantic <legend> (WCAG H71 / SC 1.3.1). */
  legend: string;
  /** Optional decorative icon displayed beside the legend text. */
  legendIcon?: React.ReactNode;
  /** Optional group description text linked to the <fieldset> via aria-describedby. */
  description?: React.ReactNode;
  /** Optional className applied to the <fieldset> element. */
  className?: string;
  /** Optional className applied to the <legend> element. */
  legendClassName?: string;
  /** Optional className applied to the description <p> element. */
  descriptionClassName?: string;
  children: React.ReactNode;
}

export const FieldsetGroup: React.FC<FieldsetGroupProps> = ({
  legend,
  legendIcon,
  description,
  className = 'space-y-1.5',
  legendClassName = 'text-xs font-bold text-gray-800 flex items-center gap-1.5',
  descriptionClassName = 'text-[11px] text-gray-500 leading-relaxed',
  children,
}) => {
  const generatedId = useId();
  const descriptionId = description ? `${generatedId}-description` : undefined;

  return (
    <fieldset
      aria-describedby={descriptionId}
      className={`border-0 p-0 m-0 min-w-0 ${className}`.trim()}
    >
      <legend className={legendClassName}>
        {legendIcon ? (
          <span aria-hidden="true" className="inline-flex items-center shrink-0">
            {legendIcon}
          </span>
        ) : null}
        {legend}
      </legend>
      {description ? (
        <p id={descriptionId} className={descriptionClassName}>
          {description}
        </p>
      ) : null}
      {children}
    </fieldset>
  );
};
