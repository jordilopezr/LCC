# LCC — Set de iconos

## svg/ (vectores maestros)
- lcc-logo.svg — logo vectorizado, fondo transparente, degradado original
- lcc-logo-mono.svg / lcc-logo-white.svg — un solo color (impresión / fondos oscuros)
- lcc-icon.svg — cuadrado 1024, transparente
- lcc-app-icon.svg — icono de app estilo macOS (cuadrado redondeado blanco + sombra)
- lcc-icon-square.svg — fondo blanco a sangre (apple-touch, tiendas)
- lcc-icon-maskable.svg — PWA maskable (dentro de la zona segura del 80%)
- lcc-icon-dark.svg — versión clara sobre fondo oscuro

## png/app/
lcc-app-128/256/512.png — el icono con fondo blanco (lcc-app-icon.svg). Los
instalan los empaquetadores de Linux (deb, rpm, AppImage, tarball → PKGBUILD),
cada uno en su carpeta `hicolor/NxN/apps`: en el dock de GNOME se ve mejor
que el transparente.

## Copias fuera de esta carpeta
- `assets/app_icon_transparent.png` ← png/lcc-logo-2048w.png (cabecera y Ajustes)
- `assets/app_icon.png` ← png/transparent/lcc-1024.png (icono de notificaciones)
- `macos/Runner/Assets.xcassets/AppIcon.appiconset/` ← flutter/macos/… del set original

Colores del degradado: #3B4556 → #43505B → #53615D → #5A6950
