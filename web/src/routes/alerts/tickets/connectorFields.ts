import type { ReactNode } from 'react';

/** A secret's field: empty keeps the saved value, so it is required only until one is saved. */
export type SecretField = (key: string, label: string, hint?: string) => ReactNode;

/** Ticket priority by incident priority (P1…) and by severity, as the connector's system names it. */
export type PriorityFields = (
  priorities: Record<string, string>,
  onPriorities: (next: Record<string, string>) => void,
) => ReactNode;

/** The props every system's settings section takes. */
export interface SystemFieldsProps<T> {
  value: T;
  onChange: (next: T) => void;
  secretField: SecretField;
  priorityFields: PriorityFields;
}

/** A comma-separated list as the words in it. */
export const words = (text: string) =>
  text
    .split(',')
    .map((word) => word.trim())
    .filter(Boolean);
