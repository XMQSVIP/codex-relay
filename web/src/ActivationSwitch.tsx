import { LoaderCircle } from 'lucide-react';

export function ActivationSwitch({
  label,
  title,
  enabled,
  pending,
  disabled,
  describedBy,
  onChange,
  children,
}: {
  label: string;
  title?: string;
  enabled: boolean;
  pending: boolean;
  disabled: boolean;
  describedBy?: string;
  onChange: (enabled: boolean) => void;
  children?: React.ReactNode;
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-label={label}
      title={title}
      aria-checked={enabled}
      aria-busy={pending}
      aria-describedby={describedBy}
      className="activation-switch"
      disabled={disabled || pending}
      onClick={() => onChange(!enabled)}
    >
      <span className="activation-switch-track" aria-hidden="true">
        <span className="activation-switch-thumb">
          {pending ? <LoaderCircle size={12} className="spin" /> : null}
        </span>
      </span>
      {children}
    </button>
  );
}
