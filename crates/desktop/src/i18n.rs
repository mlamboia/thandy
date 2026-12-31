#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Locale {
    En,
    PtBr,
    Es,
}

impl Locale {
    pub const ALL: [Locale; 3] = [Self::En, Self::PtBr, Self::Es];

    #[allow(dead_code)]
    pub fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::PtBr => "pt-BR",
            Self::Es => "es",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::PtBr => "Português (Brasil)",
            Self::Es => "Español",
        }
    }

    pub fn parse(code: &str) -> Self {
        // POSIX locale values may include a territory, codeset and modifier.
        let language = code.trim().split(['-', '_', '.', '@']).next().unwrap_or("");
        if language.eq_ignore_ascii_case("pt") {
            Self::PtBr
        } else if language.eq_ignore_ascii_case("es") {
            Self::Es
        } else {
            Self::En
        }
    }

    pub fn from_env() -> Self {
        locale_from_env(|name| std::env::var(name).ok())
    }
}

fn locale_from_env(mut read: impl FnMut(&str) -> Option<String>) -> Locale {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(&mut read)
        .find(|value| !value.trim().is_empty())
        .map_or(Locale::En, |value| Locale::parse(&value))
}

/// Translate an English UI source string, returning the input verbatim for
/// English or when no catalogue entry exists.
pub fn t(locale: Locale, english: &'static str) -> &'static str {
    if locale == Locale::En {
        return english;
    }

    let Ok(index) = CATALOGUE.binary_search_by_key(&english, |&(source, _, _)| source) else {
        return english;
    };
    let (_, pt_br, es) = CATALOGUE[index];
    match locale {
        Locale::En => english,
        Locale::PtBr => pt_br,
        Locale::Es => es,
    }
}

/// Number of catalogued English source strings.
pub fn catalogue_len() -> usize {
    CATALOGUE.len()
}

// (English source, Brazilian Portuguese, Spanish), sorted by exact English
// source text. Keep source capitalization and punctuation as shown in the UI.
static CATALOGUE: &[(&str, &str, &str)] = &[
    (
        "1–6 tools · Ctrl+C copy · Ctrl+S save · Esc close",
        "1–6 ferramentas · Ctrl+C copiar · Ctrl+S salvar · Esc fechar",
        "1–6 herramientas · Ctrl+C copiar · Ctrl+S guardar · Esc cerrar",
    ),
    ("ADJUST", "AJUSTAR", "AJUSTAR"),
    ("API Studio", "Estúdio de APIs", "Estudio de API"),
    (
        "API response copied to clipboard.",
        "Resposta da API copiada para a área de transferência.",
        "Respuesta de la API copiada al portapapeles.",
    ),
    ("AT A GLANCE", "VISÃO GERAL", "VISTA GENERAL"),
    ("ATTACHMENTS", "ANEXOS", "ARCHIVOS ADJUNTOS"),
    (
        "Abort the active HTTP execution",
        "Interrompa a requisição HTTP em andamento",
        "Interrumpe la solicitud HTTP en curso",
    ),
    (
        "Add a text field or import one or more files.",
        "Adicione um campo de texto ou importe um ou mais arquivos.",
        "Añade un campo de texto o importa uno o más archivos.",
    ),
    (
        "After the response",
        "Após a resposta",
        "Después de la respuesta",
    ),
    (
        "Allow startup",
        "Permitir a inicialização",
        "Permitir el inicio automático",
    ),
    ("Allowed values", "Valores permitidos", "Valores permitidos"),
    ("Appearance", "Aparência", "Apariencia"),
    ("Arrow", "Seta", "Flecha"),
    ("Attachments", "Anexos", "Archivos adjuntos"),
    ("Audio recording", "Gravação de áudio", "Grabación de audio"),
    (
        "Audit log",
        "Registro de auditoria",
        "Registro de auditoría",
    ),
    ("Auth", "Autorização", "Autorización"),
    (
        "Back up database",
        "Fazer backup do banco de dados",
        "Hacer una copia de seguridad de la base de datos",
    ),
    ("Background", "Fundo", "Fondo"),
    (
        "Base64 encode",
        "Codificar em Base64",
        "Codificar en Base64",
    ),
    ("Blur", "Desfocar", "Desenfocar"),
    ("Body", "Corpo", "Cuerpo"),
    ("Bold", "Marcado", "Marcado"),
    (
        "Bring in a Postman collection, environment or data dump",
        "Importe uma coleção, um ambiente ou um arquivo de dados do Postman",
        "Importa una colección, un entorno o un volcado de datos de Postman",
    ),
    (
        "Browse collections and send requests",
        "Explore coleções e envie requisições",
        "Explora colecciones y envía solicitudes",
    ),
    ("CANVAS", "TELA", "LIENZO"),
    (
        "CLIPBOARD HISTORY",
        "HISTÓRICO DA ÁREA DE TRANSFERÊNCIA",
        "HISTORIAL DEL PORTAPAPELES",
    ),
    ("COLLECTION", "COLEÇÃO", "COLECCIÓN"),
    ("COLLECTIONS", "COLEÇÕES", "COLECCIONES"),
    (
        "COMMAND PALETTE",
        "PALETA DE COMANDOS",
        "PALETA DE COMANDOS",
    ),
    ("Cancel", "Cancelar", "Cancelar"),
    (
        "Cancel running request",
        "Cancelar requisição em andamento",
        "Cancelar solicitud en curso",
    ),
    ("Cancel upload", "Cancelar envio", "Cancelar subida"),
    (
        "Choose a light or dark theme and the interface language. Changes apply immediately and are saved on this device.",
        "Escolha um tema claro ou escuro e o idioma da interface. As alterações são aplicadas imediatamente e salvas neste dispositivo.",
        "Elige un tema claro u oscuro y el idioma de la interfaz. Los cambios se aplican de inmediato y se guardan en este dispositivo.",
    ),
    (
        "Choose a request",
        "Escolher uma requisição",
        "Elegir una solicitud",
    ),
    (
        "Choose audio file",
        "Escolher arquivo de áudio",
        "Elegir archivo de audio",
    ),
    ("Choose file", "Escolher arquivo", "Elegir archivo"),
    (
        "Choose how many received requests Thandy keeps locally.",
        "Escolha quantas requisições recebidas o Thandy deve guardar no dispositivo.",
        "Elige cuántas solicitudes recibidas debe guardar Thandy en el dispositivo.",
    ),
    ("Circle", "Círculo", "Círculo"),
    ("Clear", "Limpar", "Limpiar"),
    ("Clear drawings", "Apagar desenhos", "Borrar dibujos"),
    ("Clear history", "Limpar histórico", "Borrar historial"),
    (
        "Clear recent",
        "Limpar itens recentes",
        "Borrar elementos recientes",
    ),
    (
        "Clear recent clipboard items",
        "Limpar itens recentes da área de transferência",
        "Borrar elementos recientes del portapapeles",
    ),
    (
        "Clear recent copies",
        "Limpar cópias recentes",
        "Borrar copias recientes",
    ),
    ("Clipboard", "Área de transferência", "Portapapeles"),
    (
        "Clipboard history",
        "Histórico da área de transferência",
        "Historial del portapapeles",
    ),
    (
        "Clipboard text",
        "Texto da área de transferência",
        "Texto del portapapeles",
    ),
    (
        "Collection created.",
        "Coleção criada.",
        "Colección creada.",
    ),
    (
        "Collection settings",
        "Configurações da coleção",
        "Configuración de la colección",
    ),
    ("Color", "Cor", "Color"),
    (
        "Copied text, PNG images, files and rich HTML are stored locally. Pause monitoring for private sessions or enable the token filter for text.",
        "Textos, imagens PNG, arquivos e conteúdo HTML formatado que você copia são armazenados no dispositivo. Para sessões privadas, pause o monitoramento ou ative o filtro de tokens para texto.",
        "El texto, las imágenes PNG, los archivos y el contenido HTML con formato que copias se guardan en el dispositivo. Pausa la supervisión durante las sesiones privadas o activa el filtro de tokens para el texto.",
    ),
    (
        "Copied to clipboard",
        "Copiado para a área de transferência",
        "Copiado al portapapeles",
    ),
    ("Copy", "Copiar", "Copiar"),
    ("Copy URL", "Copiar URL", "Copiar URL"),
    (
        "Copy response to clipboard",
        "Copiar resposta para a área de transferência",
        "Copiar la respuesta al portapapeles",
    ),
    (
        "Copy the visible response body",
        "Copiar o corpo visível da resposta",
        "Copiar el cuerpo visible de la respuesta",
    ),
    (
        "Copy to clipboard",
        "Copiar para a área de transferência",
        "Copiar al portapapeles",
    ),
    (
        "Could not copy the API response to the clipboard.",
        "Não foi possível copiar a resposta da API para a área de transferência.",
        "No se pudo copiar la respuesta de la API al portapapeles.",
    ),
    (
        "Create a request in the selected collection",
        "Crie uma requisição na coleção selecionada",
        "Crea una solicitud en la colección seleccionada",
    ),
    (
        "Create an action with an input and hotkey",
        "Crie uma ação com uma entrada e uma tecla de atalho",
        "Crea una acción con una entrada y una tecla de acceso rápido",
    ),
    ("Create shortcut", "Criar atalho", "Crear atajo"),
    ("Create webhook", "Criar webhook", "Crear webhook"),
    ("Crop", "Recortar", "Recortar"),
    (
        "Crop square",
        "Recortar em formato quadrado",
        "Recortar en formato cuadrado",
    ),
    (
        "Ctrl+Enter send · drag on the preview to draw",
        "Ctrl+Enter enviar · arraste na prévia para desenhar",
        "Ctrl+Enter enviar · arrastra en la vista previa para dibujar",
    ),
    (
        "Ctrl+Z undo · Ctrl+Shift+Z or Ctrl+Y redo",
        "Ctrl+Z desfazer · Ctrl+Shift+Z ou Ctrl+Y refazer",
        "Ctrl+Z deshacer · Ctrl+Shift+Z o Ctrl+Y rehacer",
    ),
    ("DRAW", "DESENHAR", "DIBUJAR"),
    ("Dark theme", "Tema escuro", "Tema oscuro"),
    ("Delete", "Excluir", "Eliminar"),
    ("Dismiss", "Dispensar", "Cerrar"),
    ("Done", "Concluído", "Listo"),
    (
        "Drop above or below an item to reorder, or onto a folder to move inside.",
        "Solte acima ou abaixo de um item para reordenar, ou sobre uma pasta para mover para dentro.",
        "Suelta encima o debajo de un elemento para reordenar, o sobre una carpeta para mover dentro.",
    ),
    ("Duplicate", "Duplicar", "Duplicar"),
    ("ENDPOINTS", "PONTOS DE ACESSO", "PUNTOS DE ACCESO"),
    ("ENVIRONMENT", "AMBIENTE", "ENTORNO"),
    (
        "Each endpoint gets its own stable path.",
        "Cada ponto de acesso recebe um caminho fixo próprio.",
        "Cada punto de acceso tiene su propia ruta fija.",
    ),
    ("Edit", "Editar", "Editar"),
    (
        "Encrypted secret vault",
        "Cofre criptografado de segredos",
        "Bóveda cifrada de secretos",
    ),
    (
        "Encrypted transfer",
        "Transferência criptografada",
        "Transferencia cifrada",
    ),
    ("Enter a name", "Digite um nome", "Escribe un nombre"),
    (
        "Execution History",
        "Histórico de execuções",
        "Historial de ejecuciones",
    ),
    (
        "Export Postman JSON",
        "Exportar JSON do Postman",
        "Exportar JSON de Postman",
    ),
    (
        "Export active environment",
        "Exportar ambiente ativo",
        "Exportar entorno activo",
    ),
    (
        "Export all saved shortcuts as an encrypted Thandy file.",
        "Exporte todos os atalhos salvos em um arquivo criptografado do Thandy.",
        "Exporta todos los atajos guardados en un archivo cifrado de Thandy.",
    ),
    (
        "Export all shortcuts",
        "Exportar todos os atalhos",
        "Exportar todos los atajos",
    ),
    (
        "Export as Postman JSON…",
        "Exportar como JSON do Postman…",
        "Exportar como JSON de Postman…",
    ),
    (
        "Export canceled.",
        "Exportação cancelada.",
        "Exportación cancelada.",
    ),
    (
        "Export encrypted selection",
        "Exportar seleção com criptografia",
        "Exportar selección cifrada",
    ),
    (
        "Export passphrase",
        "Frase secreta para exportação",
        "Frase de contraseña para la exportación",
    ),
    (
        "Export selected",
        "Exportar item selecionado",
        "Exportar elemento seleccionado",
    ),
    ("Export selection", "Exportar seleção", "Exportar selección"),
    (
        "Export the current selection or import a Thandy archive.",
        "Exporte a seleção atual ou importe um arquivo do Thandy.",
        "Exporta la selección actual o importa un archivo de Thandy.",
    ),
    ("Export…", "Exportar…", "Exportar…"),
    ("FOLDER", "PASTA", "CARPETA"),
    (
        "Favorite last clipboard item",
        "Marcar a última cópia como favorita",
        "Marcar la última copia como favorita",
    ),
    (
        "Favorites are preserved",
        "Os favoritos são mantidos",
        "Se conservan los favoritos",
    ),
    (
        "Fixed file (optional)",
        "Arquivo fixo (opcional)",
        "Archivo fijo (opcional)",
    ),
    (
        "Focus request filter",
        "Focar filtro de requisições",
        "Enfocar filtro de solicitudes",
    ),
    ("Folder created.", "Pasta criada.", "Carpeta creada."),
    (
        "Folder settings",
        "Configurações da pasta",
        "Configuración de la carpeta",
    ),
    (
        "Follow redirects",
        "Seguir redirecionamentos",
        "Seguir redirecciones",
    ),
    (
        "Global variables",
        "Variáveis globais",
        "Variables globales",
    ),
    (
        "Go to API Studio",
        "Ir para o Estúdio de APIs",
        "Ir al Estudio de API",
    ),
    (
        "Go to Execution History",
        "Ir para o histórico de execuções",
        "Ir al historial de ejecuciones",
    ),
    (
        "Go to MCP Server",
        "Ir para o servidor MCP",
        "Ir al servidor MCP",
    ),
    (
        "Go to Settings",
        "Ir para as configurações",
        "Ir a la configuración",
    ),
    ("Go to Shortcuts", "Ir para atalhos", "Ir a los atajos"),
    ("Go to Webhooks", "Ir para Webhooks", "Ir a Webhooks"),
    ("Headers", "Cabeçalhos", "Encabezados"),
    ("History", "Histórico", "Historial"),
    (
        "Image copied to clipboard",
        "Imagem copiada para a área de transferência",
        "Imagen copiada al portapapeles",
    ),
    (
        "Import Postman JSON",
        "Importar JSON do Postman",
        "Importar JSON de Postman",
    ),
    ("Import archive", "Importar arquivo", "Importar archivo"),
    (
        "Import canceled.",
        "Importação cancelada.",
        "Importación cancelada.",
    ),
    (
        "Import passphrase",
        "Frase secreta para importação",
        "Frase de contraseña para la importación",
    ),
    (
        "Inspect completed and failed runs",
        "Consulte execuções concluídas e com falha",
        "Consulta las ejecuciones completadas y fallidas",
    ),
    ("JSON body", "Corpo JSON", "Cuerpo JSON"),
    (
        "JSON field filter",
        "Filtro por campo JSON",
        "Filtro por campo JSON",
    ),
    (
        "JSON field to show and copy (optional)",
        "Campo JSON a exibir e copiar (opcional)",
        "Campo JSON que se mostrará y copiará (opcional)",
    ),
    (
        "Jump to the search box in the Requests tree",
        "Ir para a caixa de pesquisa da árvore de requisições",
        "Ir al cuadro de búsqueda del árbol de solicitudes",
    ),
    (
        "Keyboard shortcuts",
        "Atalhos de teclado",
        "Atajos de teclado",
    ),
    ("Language", "Idioma", "Idioma"),
    ("Light", "Claro", "Claro"),
    ("Light theme", "Tema claro", "Tema claro"),
    ("Line", "Linha", "Línea"),
    (
        "Local database",
        "Banco de dados local",
        "Base de datos local",
    ),
    (
        "Local preferences and encrypted data transfer.",
        "Preferências locais e transferência criptografada de dados.",
        "Preferencias locales y transferencia cifrada de datos.",
    ),
    (
        "Local run log with status, duration, size and errors.",
        "Registro local de execuções com status, duração, tamanho e erros.",
        "Registro local de ejecuciones con estado, duración, tamaño y errores.",
    ),
    ("MCP", "MCP", "MCP"),
    ("MCP Server", "Servidor MCP", "Servidor MCP"),
    ("MICROPHONE", "MICROFONE", "MICRÓFONO"),
    ("MY SHORTCUTS", "MEUS ATALHOS", "MIS ATAJOS"),
    (
        "Manage actions and global hotkeys",
        "Gerencie ações e atalhos globais",
        "Gestiona acciones y atajos globales",
    ),
    (
        "Manage agent sessions, scopes and audit log",
        "Gerencie sessões de agentes, escopos e registro de auditoria",
        "Administra sesiones de agentes, permisos y registro de auditoría",
    ),
    ("Marker", "Marcador", "Marcador"),
    ("Medium", "Médio", "Medio"),
    ("Minify", "Minificar", "Minificar"),
    ("Moving", "Movendo", "Moviendo"),
    (
        "Multipart form-data",
        "Formulário de múltiplas partes",
        "Formulario multiparte",
    ),
    ("New folder", "Nova pasta", "Nueva carpeta"),
    ("New request", "Nova requisição", "Nueva solicitud"),
    ("New shortcut", "Novo atalho", "Nuevo atajo"),
    (
        "No MCP sessions yet",
        "Ainda não há sessões MCP",
        "Aún no hay sesiones MCP",
    ),
    (
        "No audio attached yet.",
        "Nenhum áudio anexado.",
        "Aún no hay audio adjunto.",
    ),
    (
        "No clipboard items match this search.",
        "Nenhum item da área de transferência corresponde à busca.",
        "Ningún elemento del portapapeles coincide con la búsqueda.",
    ),
    (
        "No command matches this search.",
        "Nenhum comando corresponde à busca.",
        "Ningún comando coincide con la búsqueda.",
    ),
    (
        "No executions recorded yet",
        "Ainda não há execuções registradas",
        "Aún no hay ejecuciones registradas",
    ),
    (
        "No mutating or execution tool calls recorded yet.",
        "Ainda não há chamadas registradas de ferramentas que alteram dados ou executam ações.",
        "Aún no se han registrado llamadas a herramientas que modifican datos o ejecutan acciones.",
    ),
    (
        "No requests found",
        "Nenhuma requisição encontrada",
        "No se encontraron solicitudes",
    ),
    (
        "No secrets stored yet.",
        "Ainda não há segredos armazenados.",
        "Aún no hay secretos guardados.",
    ),
    (
        "No variables in this scope yet",
        "Ainda não há variáveis neste escopo",
        "Aún no hay variables en este ámbito",
    ),
    ("None", "Nenhum", "Ninguno"),
    ("Not copied", "Não copiado", "No copiado"),
    ("Not now", "Agora não", "Ahora no"),
    ("Notify", "Notificar", "Notificar"),
    (
        "Open clipboard history",
        "Abrir histórico da área de transferência",
        "Abrir el historial del portapapeles",
    ),
    ("Params", "Parâmetros", "Parámetros"),
    (
        "Pause monitoring",
        "Pausar monitoramento",
        "Pausar supervisión",
    ),
    (
        "Pause or resume clipboard monitoring",
        "Pause ou retome o monitoramento da área de transferência",
        "Pausa o reanuda la supervisión del portapapeles",
    ),
    ("Pen", "Caneta", "Pluma"),
    (
        "Pick a tool, then drag on the preview on the left to draw. Marker uses a translucent wide stroke.",
        "Escolha uma ferramenta e arraste na prévia à esquerda para desenhar. O marcador usa um traço largo translúcido.",
        "Elige una herramienta y arrastra sobre la vista previa de la izquierda para dibujar. El marcador usa un trazo ancho translúcido.",
    ),
    ("Postman", "Postman", "Postman"),
    (
        "Press your shortcut…",
        "Pressione o atalho…",
        "Pulsa tu atajo…",
    ),
    ("Prettify", "Formatar", "Formatear"),
    ("REQUEST", "REQUISIÇÃO", "SOLICITUD"),
    ("RESPONSE", "RESPOSTA", "RESPUESTA"),
    ("Raw file", "Arquivo bruto", "Archivo sin procesar"),
    (
        "Raw file body",
        "Arquivo como corpo da requisição",
        "Archivo como cuerpo de la solicitud",
    ),
    ("Ready.", "Pronto.", "Listo."),
    (
        "Reapply global shortcuts",
        "Reaplicar atalhos globais",
        "Volver a aplicar los atajos globales",
    ),
    (
        "Receive requests on local and public endpoints",
        "Receba requisições em endpoints locais e públicos",
        "Recibe solicitudes en endpoints locales y públicos",
    ),
    ("Recent copies", "Cópias recentes", "Copias recientes"),
    (
        "Recent requests",
        "Requisições recentes",
        "Solicitudes recientes",
    ),
    (
        "Record or upload audio",
        "Gravar ou enviar áudio",
        "Grabar o subir audio",
    ),
    ("Redo", "Refazer", "Rehacer"),
    ("Refresh", "Atualizar", "Actualizar"),
    ("Remove", "Remover", "Quitar"),
    ("Rename", "Renomear", "Cambiar nombre"),
    (
        "Request body",
        "Corpo da requisição",
        "Cuerpo de la solicitud",
    ),
    (
        "Request body copied.",
        "Corpo da requisição copiado.",
        "Cuerpo de la solicitud copiado.",
    ),
    (
        "Request created.",
        "Requisição criada.",
        "Solicitud creada.",
    ),
    (
        "Request headers",
        "Cabeçalhos da requisição",
        "Encabezados de la solicitud",
    ),
    (
        "Requests sent from API Studio, shortcuts and chains appear here.",
        "As requisições enviadas pelo Estúdio de APIs, pelos atalhos e pelas cadeias aparecem aqui.",
        "Aquí aparecen las solicitudes enviadas desde el Estudio de API, los atajos y las cadenas.",
    ),
    (
        "Requests sent to this URL will appear here.",
        "As requisições enviadas para esta URL aparecerão aqui.",
        "Las solicitudes enviadas a esta URL aparecerán aquí.",
    ),
    ("Reset image", "Redefinir imagem", "Restablecer imagen"),
    ("Response", "Resposta", "Respuesta"),
    (
        "Response appears here",
        "A resposta aparece aqui",
        "La respuesta aparece aquí",
    ),
    (
        "Response body",
        "Corpo da resposta",
        "Cuerpo de la respuesta",
    ),
    ("Revoke", "Revogar", "Revocar"),
    ("Run request", "Executar requisição", "Ejecutar solicitud"),
    (
        "Run selected request",
        "Executar requisição selecionada",
        "Ejecutar solicitud seleccionada",
    ),
    ("SAVED SHORTCUT", "ATALHO SALVO", "ATAJO GUARDADO"),
    (
        "SCREENSHOT EDITOR",
        "EDITOR DE CAPTURA DE TELA",
        "EDITOR DE CAPTURAS DE PANTALLA",
    ),
    ("SHORTCUTS", "ATALHOS", "ATAJOS"),
    ("Save copy", "Salvar cópia", "Guardar copia"),
    ("Save name", "Salvar nome", "Guardar nombre"),
    ("Save secret", "Salvar segredo", "Guardar secreto"),
    ("Save shortcut", "Salvar atalho", "Guardar atajo"),
    (
        "Save the current resource as a .thandy file",
        "Salve o recurso atual como um arquivo .thandy",
        "Guarda el recurso actual como archivo .thandy",
    ),
    (
        "Save the selected item as a Postman collection file",
        "Salve o item selecionado como um arquivo de coleção do Postman",
        "Guarda el elemento seleccionado como archivo de colección de Postman",
    ),
    ("Saved", "Salvo", "Guardado"),
    ("Saved shortcuts", "Atalhos salvos", "Atajos guardados"),
    ("Screenshot", "Captura de tela", "Captura de pantalla"),
    (
        "Screenshot preview unavailable",
        "Prévia da captura de tela indisponível",
        "Vista previa de la captura de pantalla no disponible",
    ),
    (
        "Search and restore copied text",
        "Busque e recupere textos copiados",
        "Busca y recupera texto copiado",
    ),
    (
        "Search clipboard history",
        "Buscar no histórico da área de transferência",
        "Buscar en el historial del portapapeles",
    ),
    ("Secret name", "Nome do segredo", "Nombre del secreto"),
    ("Secret value", "Valor do segredo", "Valor del secreto"),
    ("Select", "Selecionar", "Seleccionar"),
    (
        "Select an item to restore it to the clipboard.",
        "Selecione um item para recolocá-lo na área de transferência.",
        "Selecciona un elemento para devolverlo al portapapeles.",
    ),
    (
        "Send a request to inspect its status, headers and body.",
        "Envie uma requisição para ver o status, os cabeçalhos e o corpo da resposta.",
        "Envía una solicitud para consultar el estado, los encabezados y el cuerpo de la respuesta.",
    ),
    ("Send audio", "Enviar áudio", "Enviar audio"),
    (
        "Send the current request and show the response",
        "Enviar a requisição atual e mostrar a resposta",
        "Enviar la solicitud actual y mostrar la respuesta",
    ),
    ("Sending…", "Enviando…", "Enviando…"),
    ("Sessions", "Sessões", "Sesiones"),
    ("Settings", "Configurações", "Configuración"),
    ("Shortcut name", "Nome do atalho", "Nombre del atajo"),
    ("Shortcuts", "Atalhos", "Atajos"),
    (
        "Show or hide Thandy",
        "Mostrar ou ocultar o Thandy",
        "Mostrar u ocultar Thandy",
    ),
    (
        "Skip token-like values",
        "Ignorar valores que parecem tokens",
        "Omitir valores que parezcan tokens",
    ),
    ("Soft", "Suave", "Suave"),
    ("Square", "Quadrado", "Cuadrado"),
    (
        "Start Thandy when I sign in",
        "Iniciar o Thandy ao entrar no sistema",
        "Iniciar Thandy al iniciar sesión",
    ),
    (
        "Start Thandy with your computer?",
        "Iniciar o Thandy junto com o computador?",
        "¿Quieres iniciar Thandy con el equipo?",
    ),
    ("Start recording", "Iniciar gravação", "Iniciar grabación"),
    (
        "Start recording when I press the shortcut",
        "Iniciar a gravação ao pressionar o atalho",
        "Iniciar la grabación al pulsar el atajo",
    ),
    ("Startup", "Inicialização", "Inicio automático"),
    (
        "Startup preference saved.",
        "Preferência de inicialização salva.",
        "Se guardó la preferencia de inicio automático.",
    ),
    (
        "Startup, clipboard, secrets and transfer",
        "Inicialização, área de transferência, segredos e transferência de dados",
        "Inicio, portapapeles, secretos y transferencia de datos",
    ),
    ("Stop recording", "Parar gravação", "Detener grabación"),
    (
        "Stop recording copies temporarily",
        "Pare de registrar cópias temporariamente",
        "Deja de registrar copias temporalmente",
    ),
    ("Strip HTML", "Remover HTML", "Quitar HTML"),
    ("Stroke", "Traço", "Trazo"),
    ("Strong", "Forte", "Intenso"),
    (
        "Switch to Body to inspect the raw content.",
        "Abra a aba Corpo para ver o conteúdo bruto.",
        "Abre la pestaña Cuerpo para ver el contenido sin procesar.",
    ),
    (
        "TEXT / FILE INPUT",
        "ENTRADA DE TEXTO OU ARQUIVO",
        "ENTRADA DE TEXTO O ARCHIVO",
    ),
    ("Thandy", "Thandy", "Thandy"),
    (
        "The capture is copied to your clipboard automatically.",
        "A captura é copiada automaticamente para a área de transferência.",
        "La captura se copia automáticamente al portapapeles.",
    ),
    (
        "The encrypted vault could not be opened.",
        "Não foi possível abrir o cofre criptografado.",
        "No se pudo abrir la bóveda cifrada.",
    ),
    (
        "The original capture stays untouched. Background, crop and drawings are rendered into the copy that gets uploaded and copied to the clipboard.",
        "A captura original permanece intacta. Fundo, recorte e desenhos são renderizados na cópia que é enviada e copiada para a área de transferência.",
        "La captura original permanece intacta. El fondo, el recorte y los dibujos se renderizan en la copia que se envía y se copia al portapapeles.",
    ),
    (
        "The server returned no response body.",
        "O servidor não retornou corpo de resposta.",
        "El servidor no devolvió cuerpo de respuesta.",
    ),
    ("Theme", "Tema", "Tema"),
    ("Thick", "Grosso", "Grueso"),
    ("Thin", "Fino", "Fino"),
    (
        "This request sends no body.",
        "Esta requisição não envia um corpo.",
        "Esta solicitud no envía ningún cuerpo.",
    ),
    (
        "This response is not JSON.",
        "Esta resposta não está em JSON.",
        "Esta respuesta no está en formato JSON.",
    ),
    ("Tool", "Ferramenta", "Herramienta"),
    (
        "Transform the text before sending",
        "Transformar o texto antes de enviar",
        "Transformar el texto antes de enviarlo",
    ),
    ("Tree", "Árvore", "Árbol"),
    ("Trigger key", "Tecla de acionamento", "Tecla de activación"),
    (
        "Trim",
        "Remover espaços nas extremidades",
        "Quitar espacios al principio y al final",
    ),
    (
        "Try a different name, method, URL, or folder.",
        "Tente outro nome, método, URL ou pasta.",
        "Prueba con otro nombre, método, URL o carpeta.",
    ),
    ("Undo", "Desfazer", "Deshacer"),
    (
        "Uploading audio and waiting for the API response…",
        "Enviando o áudio e aguardando a resposta da API…",
        "Subiendo el audio y esperando la respuesta de la API…",
    ),
    (
        "Uppercase",
        "Converter para maiúsculas",
        "Convertir a mayúsculas",
    ),
    (
        "Use {{variable}} to insert scoped values.",
        "Use {{variable}} para inserir valores do escopo.",
        "Usa {{variable}} para insertar valores del ámbito.",
    ),
    (
        "Valid JSON body.",
        "Corpo JSON válido.",
        "Cuerpo JSON válido.",
    ),
    ("Validate", "Validar", "Validar"),
    ("Variables", "Variáveis", "Variables"),
    ("WORKSPACE", "ESPAÇO DE TRABALHO", "ESPACIO DE TRABAJO"),
    (
        "Waiting for request",
        "Aguardando requisição",
        "En espera de una solicitud",
    ),
    (
        "Webhook history",
        "Histórico de webhooks",
        "Historial de webhooks",
    ),
    ("Webhooks", "Webhooks", "Webhooks"),
    ("Window header", "Barra da janela", "Barra de la ventana"),
    (
        "Workspace created.",
        "Espaço de trabalho criado.",
        "Espacio de trabajo creado.",
    ),
    (
        "Workspace settings",
        "Configurações do espaço de trabalho",
        "Configuración del espacio de trabajo",
    ),
    (
        "Wrap the capture in a macOS, Windows or Linux title bar.",
        "Envolva a captura em uma barra de título do macOS, Windows ou Linux.",
        "Envuelve la captura en una barra de título de macOS, Windows o Linux.",
    ),
    (
        "Write a consistent SQLite backup to the Thandy data folder.",
        "Salve uma cópia de segurança consistente do SQLite na pasta de dados do Thandy.",
        "Guarda una copia de seguridad coherente de SQLite en la carpeta de datos de Thandy.",
    ),
    (
        "Your audio is still attached. Check the response and try again.",
        "O áudio continua anexado. Confira a resposta e tente novamente.",
        "El audio sigue adjunto. Revisa la respuesta e inténtalo de nuevo.",
    ),
    (
        "Your saved shortcuts will appear here.",
        "Seus atalhos salvos aparecerão aqui.",
        "Tus atajos guardados aparecerán aquí.",
    ),
    (
        "＋ Add files",
        "＋ Adicionar arquivos",
        "＋ Añadir archivos",
    ),
    ("＋ Add option", "＋ Adicionar opção", "＋ Añadir opción"),
    (
        "＋ Add variable",
        "＋ Adicionar variável",
        "＋ Añadir variable",
    ),
    ("＋ Collection", "＋ Coleção", "＋ Colección"),
    ("＋ Folder", "＋ Pasta", "＋ Carpeta"),
    (
        "＋ Import files",
        "＋ Importar arquivos",
        "＋ Importar archivos",
    ),
    ("＋ New", "＋ Novo", "＋ Nuevo"),
    ("＋ New shortcut", "＋ Novo atalho", "＋ Nuevo atajo"),
    ("＋ Request", "＋ Requisição", "＋ Solicitud"),
    ("＋ Text field", "＋ Campo de texto", "＋ Campo de texto"),
    ("＋ Webhook", "＋ Adicionar webhook", "＋ Añadir webhook"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn parses_language_codes_and_round_trips() {
        for (code, locale) in [
            ("en", Locale::En),
            ("EN-GB", Locale::En),
            ("pt", Locale::PtBr),
            ("pt-BR", Locale::PtBr),
            ("PT_br", Locale::PtBr),
            ("es-419", Locale::Es),
            (" Es_mX ", Locale::Es),
            ("fr-FR", Locale::En),
            ("esp", Locale::En),
            ("", Locale::En),
        ] {
            assert_eq!(Locale::parse(code), locale, "{code:?}");
        }
        for locale in Locale::ALL {
            assert_eq!(Locale::parse(locale.code()), locale);
        }
    }

    #[test]
    fn parses_posix_locale_values_in_environment_order() {
        let locale = |lc_all, lc_messages, lang| {
            locale_from_env(|name| {
                let value: Option<&str> = match name {
                    "LC_ALL" => lc_all,
                    "LC_MESSAGES" => lc_messages,
                    "LANG" => lang,
                    _ => None,
                };
                value.map(str::to_owned)
            })
        };

        assert_eq!(
            locale(Some("pt_BR.UTF-8"), Some("es_MX"), Some("en_US")),
            Locale::PtBr
        );
        assert_eq!(
            locale(Some(""), Some("es_MX.UTF-8@modifier"), Some("pt_BR")),
            Locale::Es
        );
        assert_eq!(locale(None, None, Some("pt_BR")), Locale::PtBr);
        for value in ["C", "C.UTF-8", "POSIX", "fr_FR"] {
            assert_eq!(locale(Some(value), Some("es"), Some("pt")), Locale::En);
        }
        assert_eq!(locale(None, None, None), Locale::En);
    }

    #[test]
    fn labels_and_codes_are_distinct() {
        let codes = Locale::ALL.map(Locale::code);
        let labels = Locale::ALL.map(Locale::label);
        assert_eq!(codes, ["en", "pt-BR", "es"]);
        assert_eq!(labels, ["English", "Português (Brasil)", "Español"]);
        assert_eq!(
            codes
                .into_iter()
                .chain(labels)
                .collect::<HashSet<_>>()
                .len(),
            6
        );
    }

    #[test]
    fn catalogue_is_large_enough() {
        assert!(catalogue_len() >= 140);
    }

    #[test]
    fn catalogue_is_sorted_and_fully_translated() {
        for pair in CATALOGUE.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "out of order or duplicate: {:?}, {:?}",
                pair[0].0,
                pair[1].0
            );
        }

        for &(english, pt_br, es) in CATALOGUE {
            assert!(!english.trim().is_empty());
            for (locale, translation) in [(Locale::PtBr, pt_br), (Locale::Es, es)] {
                assert_eq!(t(locale, english), translation, "{locale:?}: {english}");
                assert!(!translation.trim().is_empty(), "{locale:?}: {english}");
                // Product names, the protocol acronym, and the established technical term.
                let stays_in_english = matches!(english, "MCP" | "Postman" | "Thandy" | "Webhooks")
                    // These spellings are also the ordinary Spanish translations.
                    || (locale == Locale::Es && matches!(english, "Color" | "Variables"));
                assert_eq!(
                    translation == english,
                    stays_in_english,
                    "{locale:?}: {english}"
                );
            }
        }
    }

    #[test]
    fn translates_common_ui_strings() {
        for (english, pt_br, es) in [
            ("Settings", "Configurações", "Configuración"),
            ("Response", "Resposta", "Respuesta"),
            (
                "Clipboard history",
                "Histórico da área de transferência",
                "Historial del portapapeles",
            ),
            ("Light theme", "Tema claro", "Tema claro"),
            ("Dark theme", "Tema escuro", "Tema oscuro"),
            (
                "Execution History",
                "Histórico de execuções",
                "Historial de ejecuciones",
            ),
            ("MCP Server", "Servidor MCP", "Servidor MCP"),
        ] {
            assert_eq!(t(Locale::PtBr, english), pt_br);
            assert_eq!(t(Locale::Es, english), es);
        }
    }

    #[test]
    fn falls_back_to_the_original_input() {
        let unknown = "A UI string outside the catalogue";
        for locale in Locale::ALL {
            assert!(std::ptr::eq(t(locale, unknown), unknown));
        }
        let known = "Settings";
        assert!(std::ptr::eq(t(Locale::En, known), known));
    }
}
