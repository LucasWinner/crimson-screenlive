# Changelog

Todas as mudanças notáveis neste projeto são documentadas neste arquivo.
O formato é baseado em [Keep a Changelog](https://keepachangelog.com/pt-BR/1.1.0/) e este projeto segue [Versionamento Semântico](https://semver.org/lang/pt-BR/).

## [1.0.5] - 2026-12-11

### Adicionado
- **Compensação automática de rede em 3 camadas e suporte a até 8 espectadores:** aumento do limite simultâneo de espectadores (`MAX_VIEWERS = 8` no streamer e `MAX_PEERS = 10` na sinalização), proteção global de upload, rebaixamento individual automático para `720p60` suave apenas para quem oscilar (com retorno automático à qualidade total) e toggle **Compensação automática de rede** em ⚙️ Configurações.
- **Estatísticas avançadas em tempo real:** novo painel acessível pelo botão **Estatísticas** (ao transmitir ou assistir) com FPS real codificado/decodificado, bitrate efetivo vs. alvo, upload/download real, gráfico sparkline dos últimos 60 s, tiers/encoders ativos, tabela detalhada por espectador (codec, rota Direta/TURN, taxa, RTT, jitter, perda %, overruns/NACK, estado) e cópia rápida de diagnóstico.
- **Voltar para versão anterior (rollback):** nova opção **Voltar versão** em ⚙️ Configurações que lista releases anteriores assinadas no GitHub (`latest.json`), valida a assinatura Ed25519 via `tauri-plugin-updater`, baixa/instala a versão escolhida preservando suas configurações e registra `skipVersion` para não re-sugerir automaticamente a versão anterior problemática na inicialização.

### Corrigido
- **Travamentos, artefatos de imagem e baixo FPS em transmissões com 5+ espectadores:** habilitado NACK/RTX nos transceivers WebRTC, `plc`/`inband-fec` no `opusdec`, jitterbuffer de `180 ms`, filtro de AV1 apenas para decodificação por hardware real no viewer (evitando queda de FPS por CPU), gate `drop-until-keyframe` por espectador, descarte de queries `ALLOCATION` em tiers dinâmicos e watchdog PLI anti-congelamento.
- **Estabilidade do app desktop e sinalização:** corrigido hot-swap automático de áudio ao abrir/reiniciar o Discord, reconexão não-bloqueante da sala, foco de teclado e atalho `Ctrl+Shift+M` no player, fechamento limpo quando ocioso e poda de sockets zumbis com envio seguro no Worker de sinalização.

## [1.0.4] - 2026-12-01

### Adicionado
- **Barra do player auto-ocultável em tela cheia (Windows):** no modo tela cheia do player integrado, a barra inferior de controles se oculta automaticamente após 1,8 s de inatividade (expandindo o vídeo para 100% da tela) e reaparece ao mover o mouse para a borda inferior ou arrastar o volume.
- **Teste E2E visual automatizado (`scripts/e2e-visual.mjs`):** sobe servidor local, abre duas instâncias isoladas (`SCREENLIVE_CONFIG_DIR` + CDP), cria/entra em sala, transmite janela de teste, valida vídeo embutido sem janela separada, valida ocultação da barra em tela cheia e salva prints de todas as etapas em `target/e2e-screenshots/`.

### Corrigido
- **Atalho `Alt+Enter` em tela cheia no player embutido:** desativado `fullscreen-on-alt-enter` no sink D3D11/D3D12 quando embutido no Tauri para evitar conflito com o gerenciamento de tela cheia da janela do player; cliques no vídeo também não roubam foco de teclado da janela ativa.

## [1.0.3] - 2026-12-01

### Corrigido
- **Congelamento ao parar transmissão ou fechar player:** `Streamer::stop()` e `Viewer::stop()` agora executam em thread em segundo plano em vez de bloquear a thread principal da UI/Win32 durante `set_state(Null)` e limpeza DXGI/WASAPI.
- **Diagnóstico de falha ao assistir:** falhas de `ice-connection-state` e erros ao vincular o stream no `decodebin`/sink agora são reportados na UI em vez de manterem o player travado em "Conectando…".

## [1.0.2] - 2026-12-01

### Corrigido
- **Fallback automático de encoder (notebooks com vídeo híbrido):** se o encoder selecionado falhar ao abrir sessão na inicialização (como `nvd3d11h264enc` / `nvd3d11av1enc` quando a tela está na GPU integrada e o contexto D3D11 não pertence à NVIDIA), o app agora testa e troca automaticamente para o próximo encoder compatível (`nvh264enc` / `nvav1enc` mantendo a GPU dedicada NVIDIA, ou Quick Sync / Media Foundation / OpenH264).

## [1.0.1] - 2026-12-01

### Corrigido
- **Vídeo embutido no player (Windows):** corrigido conflito entre `bus.stream()` e `bus.set_sync_handler()` que fazia o `Direct3D12 Renderer` abrir em uma janela separada em vez de renderizar dentro da janela do player (`PlayerSurface`). Agora `Viewer::bus_messages()` unifica o `sync_handler` e aplica o `HWND` diretamente no `VideoOverlay` do sink.

### Adicionado
- **Qualidade da transmissão no player:** a barra de status ao assistir agora exibe resolução e codec em tempo real junto do FPS (ex.: `1440p · 60 fps · AV1`).

## [1.0.0] - 2026-11-24

### Adicionado
- **Player integrado (Windows):** nova janela dedicada do Tauri (`player.html`) com vídeo por hardware embutido via `GstVideoOverlay` + barra inferior de controles (nome, FPS, latência, perda de pacotes, indicador `VIA SERVIDOR`, mudo, slider de volume 0–150%, tela cheia com `F11`/`Alt+Enter`/`Esc` e botão Parar).
- **Negociação de codec e dual-codec simultâneo (`AV1` + `H.264`):** `Payload::Watch` anuncia os codecs suportados (`["av1", "h264"]`). Se um espectador só suportar H.264 enquanto outros usam AV1, o streamer sobe um segundo encoder H.264 paralelo no mesmo `raw_tee` sem prejudicar a qualidade AV1 dos demais, desligando-o quando não houver mais espectadores H.264.
- **Exclusão dinâmica de Discord ao vivo:** se o Discord for aberto depois do início de uma transmissão no modo sem Discord, o áudio é trocado automaticamente via `PadProbeType::IDLE` no `atee` sem interromper o vídeo nem desconectar espectadores.
- **Reconexão automática na sala:** quedas momentâneas do WebSocket disparam até 4 tentativas automáticas com backoff (`1s → 2s → 4s → 8s`), preservando transmissão e retomando visualização.
- **Atalhos globais em jogo:** `Ctrl+Shift+M` (alternar mudo do espectador) e `Ctrl+Shift+S` (parar transmissão) configuráveis em ⚙️ Configurações.
- **Medidor mensal do TURN nas Configurações:** exibe uso atual vs teto configurado (`GET /usage`) com barra de progresso.
- **Suporte Linux (Wayland/X11):** captura de tela/janela via `xdg-desktop-portal` (`ashpd`) + `pipewiresrc` (`core/src/capture.rs`) e job de verificação Linux no CI.
- **CI/CD em Node 24 nativo:** workflows atualizados para `actions/checkout@v7`, `actions/setup-node@v7`, `softprops/action-gh-release@v3` e `FORCE_JAVASCRIPT_ACTIONS_TO_NODE24=true`.

## [0.7.1] - 2026-11-24

### Corrigido
- Tradução da mensagem de chave de acesso inválida/ausente também ao criar sala, reexibindo automaticamente o card **Conectar a um servidor** para colar um convite `csl1:...` válido.
- Feedback claro ao clicar em **Colar convite** em ⚙️ Configurações (indicando se o convite inclui servidor + chave ou apenas URL) e persistência aguardada antes de criar/entrar na sala.
- Formatação das notas do manifesto `latest.json` no workflow de release.

## [0.7.0] - 2026-11-24

### Adicionado
- **Servidor e chave configuráveis no app (BYO Server):** campo **Chave de acesso** (`x-screenlive-key`) em ⚙️ Configurações, card de configuração inicial na tela de boas-vindas e importação/exportação em 1 clique via convite `csl1:...` (`scripts/gen-invite.mjs`, **Colar convite** / **Copiar convite**).
- Flag `--key` na CLI (`screenlive-cli`) e construtor `Server::with_key` em `screenlive-core`.

### Alterado
- **Segurança da build pública:** removidos o endereço pessoal de Worker padrão e a `.app-key` embutida da release do GitHub (`.github/workflows/release.yml`, `app/src-tauri/src/settings.rs`, `core/src/bin/cli.rs`, `signaling/wrangler.toml`). Agora quem baixa pelo GitHub não acessa nenhum servidor privado sem receber um convite ou subir seu próprio Worker.

## [0.6.0] - 2026-11-24

### Adicionado
- **Suporte a AV1 por hardware**: seleção automática de `amfav1enc`, `nvd3d11av1enc`/`nvav1enc` e `qsvav1enc` quando disponível, com fallback automático para H.264 e decodificação em hardware (`d3d11av1dec`/`d3d12av1dec`) ou CPU leve (`dav1ddec`).
- **Seletor de codec e bitrate**: escolha de codec (`Automático`, `AV1`, `H.264`) em ⚙️ Configurações e seletor de bitrate (`Auto` ou manual de `2,5` a `20 Mbps`) na tela de transmissão.
- **Captura de janela específica**: além de monitores inteiros, agora é possível selecionar janelas individuais via Windows Graphics Capture (`d3d11screencapturesrc capture-api=wgc`).
- **Conversão de cores/gamma D3D11**: `d3d11convert` configurado com `gamma-mode=remap primaries-mode=fast` para melhor fidelidade em telas modernas.
- **Controle de volume e mudo no espectador**: elemento `volume` no pipeline de áudio com slider (`0%–150%`) e botão de mudo persistidos nas configurações.
- **Resiliência de áudio (Opus FEC)**: `opusenc` configurado com `inband-fec=true packet-loss-percentage=10`.
- **Telemetria de rede e bitrate adaptativo**: exibição de latência (RTT) e perda de pacotes; no modo `Auto`, redução gradual de bitrate em caso de perda sustentada (>5%) e recuperação quando a rede estabiliza.
- **Detecção tardia de Discord**: aviso na UI caso o Discord seja aberto depois do início de uma transmissão no modo "PC inteiro menos Discord".
- **Bandeja do sistema (System Tray)**: minimiza para a bandeja ao fechar no `X` enquanto estiver transmitindo ou assistindo, com menu para abrir ou sair com segurança.
- **Atualização automática (`tauri-plugin-updater`)** e workflows de **CI/Release no GitHub Actions**.
- **Testes automatizados** no servidor de sinalização (`signaling/scripts/unit.test.mjs`) e loopback WebRTC AV1 em `screenlive-core`.

### Alterado
- **Sinalização (`signaling/`)**:
  - `GET /usage` agora exige a chave do app (`x-screenlive-key`) quando `REQUIRE_APP_KEY != "false"`.
  - Adicionado rate limit por socket em `turn-usage` e redução do limite por reporte para 250 MB.
  - `Usage.fetch` atualizado para transação atômica evitando *lost updates*.
  - `Room.fetch` passa a buscar credenciais ICE/TURN antes de aceitar o WebSocket, eliminando *race conditions* antes do `welcome`.
- **Core & App**:
  - Timeouts explícitos em HTTP/WebSocket e verificação real de `Pong` no keepalive de 20 s.
  - Fallback CPU `openh264enc` compatível com as DLLs BSD empacotadas no instalador.
  - Captura por aplicativo (`AudioChoice::App`) agora resolve o processo raiz para funcionar com apps minimizados/multi-processo.
  - `Fullscreen` corrigido em `d3d11videosink`/`d3d12videosink` (`fullscreen-toggle-mode=property+alt-enter`).
  - `settings::load` não sobrescreve mais `http://127.0.0.1:8787`, permitindo desenvolvimento local normalmente.

### Removido
- Removido o lançador portátil (`portable/` e `app/scripts/make-portable.mjs`), mantendo apenas o instalador padrão NSIS.

## [0.5.0] - 2026-11-19
- Qualidade total sobre TURN, presets 30/60 FPS, lançador portátil em arquivo único.
