# auth_status comprueba que Google acepta la sesión

Fecha: 2026-10-01 · Rama: 27H1-Preview · Estado: **spec aprobada el 2026-10-27**, con los cambios de la
revisión contra el código de ese día (resumen al final, en *Revisión del 2026-10-27*)
Sigue a: `2026-09-30-auth-status-keyring-design.md` (el llavero) y al commit 981761f (sin reintentos para `notAuthenticated`).

## Problema

Desde la .43, con el motor nativo, `auth_status` da `authenticated = true` cuando la credencial de la
cuenta activa **se lee** del llavero. Que se lea no significa que Google la acepte. En la QA del
2026-10-01, tras desbloquear el llavero, Google rechazó el refresh token (`invalid_grant`). La app se
creía autenticada, mostraba el panel y fallaban todos los listados. El usuario tuvo que deducir que
había que volver a iniciar sesión.

`auth_status` contesta "la leo"; la app lo entiende como "sirve".

## Lo que ya existe y se conserva

- `GcpSessionBanner` (clase en `gcp_session_banner.dart:12`, montado en `main.dart:473`): aviso de "sesión caducada" con un botón para volver a iniciar
  sesión. Aparece cuando `projectsProvider` o `instancesProvider` fallan con `notAuthenticated`.
  Desde 981761f ese fallo no se reintenta, así que el aviso debería aparecer al primer fallo. Cubre
  la sesión que caduca **con la app abierta**, que la comprobación al arrancar no puede ver. No se
  toca; se verifica en la QA.
- `oauth::refresh_access_token` ya distingue tres salidas: `RefreshOutcome::Token`,
  `RefreshOutcome::NeedsReauth` (`invalid_grant`, `rapt_required`, `invalid_rapt`) y `Err` (red, 5xx,
  timeout del cliente de 30 s, que su comentario declara transitorio).
- `TOKEN_CACHE` (`gcp_rest_client.rs`): token de acceso de 300 s, etiquetado por motor. El cerrojo se
  mantiene durante toda la obtención; los listados lo usan a través de
  `GcpAuthClient::get_access_token`.

## Mediciones (2026-10-01, desde esta máquina)

| Qué | Resultado |
|---|---|
| `refresh_access_token` con red, 5 veces seguidas | `Token` en 178 / 191 / 180 / 150 / 268 ms |
| Lo mismo dentro de `bwrap --unshare-net` (sin red) | `Err` ("Token refresh request failed: error sending request…") en unos 20 ms |
| Red que pierde paquetes | No medido: lo acota el timeout del cliente HTTP, 30 s |

## Diseño

### Rust: la comprobación (enfoque A)

- Un tipo nuevo en `gcp_rest_client`: `SessionCheck { Accepted, Rejected, Unverified }`.
- Una función pura `session_check_from(Result<RefreshOutcome>) -> SessionCheck`:
  - `Ok(Token)` → `Accepted`;
  - `Ok(NeedsReauth)` → `Rejected`;
  - `Err(_)` → `Unverified`.
- `check_native_session(plazo) -> SessionCheck`, todo bajo el mismo cerrojo de `TOKEN_CACHE` que usa
  `get_access_token`:
  - Si hay un token del motor nativo en la caché, dentro de su TTL, devuelve `Accepted`: Google lo
    emitió hace menos de 5 minutos.
  - Si no, carga el refresh token de la cuenta activa, hace el intercambio y lo clasifica con
    `session_check_from`. Con `Token`, **guarda el token en la caché**: los listados que vienen
    detrás lo reutilizan y no hay un segundo intercambio.
  - Todo bajo `tokio::time::timeout(plazo, …)`. Si se agota, devuelve `Unverified`. Al soltar el
    future se libera el cerrojo.
  - Un fallo al cargar el refresh token (no debería ocurrir, porque `auth_status` solo llega aquí si
    la credencial es `Readable`) también da `Unverified`.
  - **`Rejected` no se guarda.** Al arrancar con una sesión muerta puede haber hasta tres
    intercambios: el de la comprobación, el que repite `MultiProjectNotifier`
    (`gcloud_provider.dart:2105`) y el del primer listado de instancias. Es un camino de fallo que
    ocurre una vez, y cada intercambio cuesta unos 20 ms. Guardar el rechazo crearía un estado que
    habría que vaciar al volver a iniciar sesión, y si se olvida, la sesión nueva parece muerta. Con
    `Token` el cerrojo deja un solo intercambio, que es el caso que importa.
  - **La caché llega como parámetro** (`&TokenCache`), no se lee del `TOKEN_CACHE` global, para que
    los tests no la compartan con el resto de la suite de cargo (mismo patrón que
    `InFlightReads::default()`). Producción le pasa `&TOKEN_CACHE`. El token aceptado se guarda con
    la etiqueta `Native` **explícita**, no la que diga `auth_engine()` en ese momento.
  - **Cada intercambio deja una línea `info!`** con su origen (`session_check` o `access_token`) y,
    si da `Unverified`, el motivo (plazo agotado, error de red, `invalid_client`…). Hoy la traza es
    `debug!` (`gcp_rest_client.rs:246`), y sin esto la QA 1 no se puede leer en el log. Lo mismo para
    una build compilada sin el secreto de cliente: Google contesta `invalid_client`, que va a `Err` y
    por tanto a `Unverified`. La línea tiene que decirlo, o esa build parecerá sana.
- La parte de intercambio y clasificación se comparte con `token_from_native_session`, para que
  `get_access_token` y la comprobación no puedan discrepar. `get_access_token` sigue convirtiendo
  `NeedsReauth` en el error de siempre, con el marcador `(invalid_grant)`.

### Rust: `auth_status`

- `SESSION_CHECK_TIMEOUT = 2 s`.
- Con el motor nativo, **solo** si la credencial es `Readable`, se llama a
  `check_native_session(SESSION_CHECK_TIMEOUT)`. En cualquier otro estado del llavero no se pregunta
  a Google.
- `AuthStatus` gana `pub session_rejected: bool`. Con el motor gcloud siempre es `false`.
- `auth_status_for` (pura) recibe también el resultado de la comprobación:

  | Motor | Credencial (llavero) | Google | authenticated | keyring_problem | session_rejected |
  |---|---|---|---|---|---|
  | gcloud | — | — | como hoy | None | false |
  | nativo | sin cuenta | — | false | None | false |
  | nativo | Missing | — | false | None | false |
  | nativo | Unreachable / Refused / Pending | — | false | el que corresponda | false |
  | nativo | Readable | Accepted | true | None | false |
  | nativo | Readable | **Rejected** | **false** | None | **true** |
  | nativo | Readable | Unverified | true | None | false |
  | nativo | Unclear | — (no se pregunta) | true | None | false |

  `Unverified` y `Unclear` conservan la respuesta de hoy. Sin red no se puede saber si la sesión
  vale, y mandar a iniciar sesión sería afirmar algo que no se sabe. Si estaba muerta, el aviso lo
  dirá en cuanto falle el primer listado.

### El plazo de 2 s

- **Por qué 2 s.** La red sana contesta en 150–268 ms (medido); 2 s son unas 8 veces eso. Sin red,
  el fallo llega en unos 20 ms, sin esperar al plazo.
- **Qué cuesta cada error.**
  - Plazo agotado = `Unverified` = `authenticated` como hoy. Un plazo corto solo cuesta no detectar
    al arrancar una sesión muerta sobre una red lenta, y el aviso la detecta después.
  - Un plazo largo deja el panel entero esperando (`main.dart:647`), sin explicación.
  - El error barato es el primero.
- **Peor caso del arranque.** La comprobación de Google solo se hace si el llavero contestó
  `Readable` dentro de sus 3 s (`CREDENTIAL_READ_TIMEOUT`). El máximo teórico es casi 5 s: un
  llavero que contesta justo antes de su plazo más una red lenta que agota los 2 s. Con un diálogo
  de desbloqueo sin contestar la credencial queda `Pending` y a Google ni se le pregunta (3 s). El
  caso sano medido es unos 69 ms (llavero) + 150–268 ms (Google).

### Puente

`AuthStatus` gana un campo, así que hay que regenerar el puente. Por el punto ciego ya medido, el
content hash no cambiará (hoy es `-2131372836` en los dos lados), así que comparar hashes no prueba
nada: son iguales por construcción. Se reconstruyen los dos lados juntos, y la prueba de que el
campo cruza es **verlo decodificado en Dart**: `sessionRejected=true` en la pantalla de la QA 3, con
una build cuyo `libnative.so` se ha comprobado que es el que carga el bundle (no `target/release`).

### Dart

- `statusMapFor` añade `'sessionRejected'`.
- `dashboardGateFor` no cambia de orden: `sessionRejected` implica `authenticated = false`, así que
  cae en `signIn`. El orden ya fijado (llavero antes que iniciar sesión) sigue valiendo, porque los
  dos estados no se dan a la vez.
- Rama `signIn` de `DashboardScreen`: si `status['sessionRejected'] == true`, encima del botón de
  iniciar sesión aparece una línea: "Google ya no acepta tu sesión; inicia sesión otra vez." (No
  "caducado o revocado": `rapt_required`/`invalid_rapt` también caen aquí, y en ese caso no es ni lo
  uno ni lo otro. Mandar a iniciar sesión sí es lo correcto en los tres, porque el login interactivo
  resuelve el RAPT.) La línea sale de un widget pequeño y testeable (`SessionRejectedNote`), para no
  tener que montar `main.dart` en un test.
- **El aviso y la pantalla de iniciar sesión no conviven.** `instancesProvider`
  (`gcloud_provider.dart:363`) no espera a `gcloudStatusProvider`: arranca en el primer frame con el
  proyecto guardado (`:351`), y el aviso lo vigila desde `main.dart:473`. Con `Rejected` saldrían a
  la vez la nota de la pantalla de iniciar sesión y el aviso. Y cada botón refresca solo su mitad:
  `_reauth` del aviso (`gcp_session_banner.dart:29-30`) invalida `projectsProvider` e
  `instancesProvider` pero no `gcloudStatusProvider`, así que tras iniciar sesión se seguiría viendo
  la pantalla de iniciar sesión; el botón de esa pantalla (`main.dart:614-616`) invalida
  `gcloudStatusProvider` y `multiProjectProvider` pero no `projectsProvider` ni `instancesProvider`,
  así que el aviso podría seguir arriba. Se arregla en dos partes:
  - `GcpSessionBanner` no se pinta cuando la puerta es `signIn`: esa pantalla ya dice lo mismo, y
    con un botón;
  - los dos caminos de volver a iniciar sesión invalidan lo mismo (`gcloudStatusProvider`,
    `multiProjectProvider`, `projectsProvider`, `instancesProvider`), desde una sola función, para
    que no puedan volver a separarse.
- l10n EN+ES: una clave nueva.

## Fuera de alcance

- Comprobar periódicamente con la app abierta. Ese caso lo cubre el aviso.
- El motor gcloud: su autenticación la decide `gcloud`.
- Cambiar el timeout de 30 s de `refresh_access_token` para los listados.

## Tests

- Rust:
  - tabla de `session_check_from` (las tres salidas);
  - tabla de `auth_status_for` (la de arriba, incluida la fila gcloud con `Rejected` de entrada, que
    no debe dar `session_rejected`);
  - `check_native_session` devuelve `Accepted` desde la caché sin intercambiar, y `Unverified`
    cuando se agota el plazo. Para no depender de la red, con el intercambio inyectado; mismo patrón
    que `InFlightReads` con su lector inyectado. Cada test con su propia caché, nunca `TOKEN_CACHE`;
  - `Rejected` no deja nada en la caché, y `Accepted` deja el token con la etiqueta `Native` aunque
    el motor global diga otra cosa;
  - tras agotarse el plazo, la caché se puede volver a tomar (el cerrojo se soltó);
  - mutaciones sobre todo lo anterior.
- Dart:
  - `statusMapFor` con `sessionRejected`, ida y vuelta;
  - `dashboardGateFor`, que `sessionRejected` da `signIn`;
  - test de widget de `SessionRejectedNote`;
  - la nota entra en `es_overflow_test`;
  - `GcpSessionBanner` con un error `notAuthenticated` **y** la puerta en `signIn` no pinta nada;
  - la función común de volver a iniciar sesión invalida los cuatro providers (un test por
    provider, para que quitar uno se note).
- **Sin test, a propósito:** el pegamento de `auth_status` que solo pregunta a Google si la
  credencial es `Readable`. Es el mismo hueco ya anotado en `accounts.rs:381` (hace falta el llavero
  real). Lo cubren las QA 3 (`Readable` → se pregunta) y la del llavero bloqueado del SG-E item 3
  (`Pending` → no se pregunta: ninguna línea de intercambio en el log).

## QA real

**Todas con una build que lleve el secreto de cliente** (compilada con `LCC_REQUIRE_OAUTH_SECRET=1`).
Sin él, Google contesta `invalid_client`, todo da `Unverified` y las QA 1 y 3 pasarían en falso.

1. **Arranque sano:** el panel sale sin ninguna espera visible. En el log, **una** línea de
   intercambio con la sesión sana (la de `session_check`), y los listados reutilizan su token: ninguna
   línea de `access_token` en los primeros 5 minutos.
2. **Sin red** (`bwrap --unshare-net`, la app gráfica funciona por sockets de ruta): se ve el panel
   (`Unverified`), no la pantalla de iniciar sesión. Los listados fallan por red y NO sale el aviso
   de sesión caducada.
3. **Sesión rechazada:** **con el consentimiento del usuario**, revocar en Google el refresh token de
   LCC. Hay que volver a iniciar sesión después.
   - Al arrancar, **con un proyecto guardado** (el caso en que el listado de instancias arranca
     solo): pantalla de iniciar sesión con la línea de sesión rechazada, y **sin** el aviso encima.
     Iniciar sesión desde ese botón lleva al panel, y el aviso no aparece después.
   - Con la app abierta (revocar después de arrancar y forzar un listado): el aviso de arriba sale al
     primer fallo, sin reintentos, y la lista de proyectos deja de intentarlo. Iniciar sesión desde
     **el aviso** lleva al panel con los listados cargando, sin pasar por la pantalla de iniciar
     sesión.
4. **Plazo agotado:** la red contesta pero Google no. `HTTPS_PROXY=http://127.0.0.1:18080` con un
   listener que acepta la conexión y no contesta nunca (`nc -lk 127.0.0.1 18080`). Antes de dar por
   buena la prueba, confirmar en el log que el intercambio pasó por el proxy (que `nc` vio el
   `CONNECT oauth2.googleapis.com:443`): si el cliente HTTP no respeta `HTTPS_PROXY`, la prueba no
   ejerce el plazo y pasa en falso. Se ve el panel, no la pantalla de iniciar sesión. En el log, la
   línea de intercambio da `Unverified` con motivo "plazo agotado" a unos **2 s** del arranque, no a
   los 30 s del cliente HTTP. Después, quitado el proxy y pulsado *Actualizar*, los listados avanzan:
   eso prueba que el cerrojo se soltó.

## Revisión del 2026-10-27

Revisada contra el código de `27H1-Preview` en `da3a8c1`. El núcleo se mantiene: las tres salidas de
`refresh_access_token` (`oauth.rs:414`, `:426`), `TOKEN_CACHE` con TTL de 300 s y etiqueta de motor
(`gcp_rest_client.rs:119-127`), el cerrojo que `tokio::time::timeout` suelta bien al cancelar, y la
caché, que todas las rutas de cambio de cuenta vacían (no puede dar `Accepted` con el token de otra
cuenta). Lo que cambió respecto a la versión del 2026-10-01:

| | Cambio | Por qué |
|---|---|---|
| 1 | El aviso no se pinta en `signIn`, y los dos botones de volver a iniciar sesión invalidan lo mismo | Con `Rejected` salían los dos mensajes a la vez, y cada botón dejaba al otro atascado |
| 2 | `Rejected` no se guarda (decidido); la QA 1 pide un intercambio solo con la sesión sana; cada intercambio, a `info!` | El "único intercambio" no se cumplía con la sesión rechazada, y la traza en `debug!` no se veía |
| 3 | QA 4 nueva: plazo agotado con un proxy mudo | Sin red el fallo llega en 20 ms; nada probaba los 2 s |
| 4 | Caché por parámetro en los tests, más tres tests nuevos; el hueco sin test, nombrado | El `TOKEN_CACHE` global se comparte con los tests de cargo que corren en paralelo |
| 5 | Texto: "Google ya no acepta tu sesión" | "Caducado o revocado" no describe el RAPT |
| 6 | La prueba del puente es ver `sessionRejected` decodificado, no comparar hashes | Los hashes son iguales por construcción |
| 7 | QA solo con build que lleve el secreto, y `Unverified` registra su motivo | Sin secreto todo da `Unverified` en silencio y la QA pasa en falso |

Citas de línea actualizadas: la clase del aviso está en `gcp_session_banner.dart:12` (en
`main.dart:473` solo se monta) y el spinner del panel está en `main.dart:647`.
