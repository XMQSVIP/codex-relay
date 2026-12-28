export const accountConcurrencyRange = { min: 1, max: 30 } as const;

export function validAccountConcurrency(value: unknown): value is number {
  return (
    typeof value === 'number' &&
    Number.isInteger(value) &&
    value >= accountConcurrencyRange.min &&
    value <= accountConcurrencyRange.max
  );
}
