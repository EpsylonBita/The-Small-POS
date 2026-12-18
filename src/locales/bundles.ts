// Synchronous catalogue for validation and tests. Runtime imports one language at a time.
import en from './en.bundle';
import el from './el.bundle';
import de from './de.bundle';
import fr from './fr.bundle';
import it from './it.bundle';
import sq from './sq.bundle';

export const localeBundles = { en, el, de, fr, it, sq } as const;
