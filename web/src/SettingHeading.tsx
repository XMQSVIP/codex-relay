import type { ReactNode } from 'react';
import { CircleHelp, type LucideIcon } from 'lucide-react';
import './setting-help.css';

export function SettingHeading({
  id,
  icon: Icon,
  title,
  children,
}: {
  id: string;
  icon: LucideIcon;
  title: string;
  children: ReactNode;
}) {
  return (
    <div className="setting-heading">
      <h3 id={id}>
        <Icon size={17} aria-hidden="true" />
        {title}
      </h3>
      <SettingHelp id={id} title={title}>
        {children}
      </SettingHelp>
    </div>
  );
}

export function SettingHelp({
  id,
  title,
  children,
}: {
  id: string;
  title: string;
  children: ReactNode;
}) {
  const helpId = id + '-info';
  return (
    <>
      <button
        type="button"
        className="setting-help-trigger"
        aria-label={title + '说明'}
        aria-describedby={helpId}
        popoverTarget={helpId}
      >
        <CircleHelp size={16} aria-hidden="true" />
      </button>
      <div className="setting-help" id={helpId} popover="auto" role="note" aria-labelledby={id}>
        {children}
      </div>
    </>
  );
}
