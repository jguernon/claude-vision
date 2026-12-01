// Service worker minimal : il rend l'app installable (Chrome, en HTTPS) ;
// tout passe par le réseau, rien n'est mis en cache.
self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', (e) => e.waitUntil(self.clients.claim()));
self.addEventListener('fetch', () => {});
