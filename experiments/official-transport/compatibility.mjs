// Keep local protocol checks and the candidate SDK upgrade gate in sync.
export const compatibilityTests = Object.freeze([
  'profiles::oauth::official::',
  'profiles::login::official::',
  'profiles::compaction::',
  'profiles::search::',
  'profiles::images::',
  'profiles::native_tools::',
  'profiles::quota::',
  'profiles::subscription::',
  'profiles::siwc::',
  'responses::request::compaction::',
  'responses::reuse::wire::',
  'documents::',
  'attachments::',
  'media::verified::',
]);
