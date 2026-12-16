//! Numeric identifiers of VS Code's `MainThread*` RPC proxies.
//!
//! The extension host addresses the workbench by numeric proxy id. Those ids are
//! derived from the order of `createProxyIdentifier` calls in the pinned
//! `extHost.protocol.ts`, so they are stable only for the host build this
//! runtime was written against. They must never surface as public BSH commands;
//! this module is the private adapter between the wire ids and readable names.

/// `(id, proxy name, shape name)` for every `MainThread*` proxy in the pinned host.
///
/// The third field is upstream's shape name, which occasionally differs from the
/// context key (`MainThreadDiaglogs` is an upstream typo). Only the id is used on
/// the wire; the names exist for routing and diagnostics.
pub(super) const MAIN_THREAD_PROXIES: &[(u8, &str, &str)] = &[
    (1, "MainThreadAuthentication", "MainThreadAuthentication"),
    (2, "MainThreadBulkEdits", "MainThreadBulkEdits"),
    (3, "MainThreadLanguageModels", "MainThreadLanguageModels"),
    (4, "MainThreadEmbeddings", "MainThreadEmbeddings"),
    (5, "MainThreadChatAgents2", "MainThreadChatAgents2"),
    (6, "MainThreadCodeMapper", "MainThreadCodeMapper"),
    (7, "MainThreadLanguageModelTools", "MainThreadChatSkills"),
    (8, "MainThreadGitExtension", "MainThreadGitExtension"),
    (9, "MainThreadClipboard", "MainThreadClipboard"),
    (10, "MainThreadCommands", "MainThreadCommands"),
    (11, "MainThreadComments", "MainThreadComments"),
    (12, "MainThreadConfiguration", "MainThreadConfiguration"),
    (13, "MainThreadConsole", "MainThreadConsole"),
    (14, "MainThreadDebugService", "MainThreadDebugService"),
    (15, "MainThreadDecorations", "MainThreadDecorations"),
    (16, "MainThreadDiagnostics", "MainThreadDiagnostics"),
    (17, "MainThreadDialogs", "MainThreadDiaglogs"),
    (18, "MainThreadDocuments", "MainThreadDocuments"),
    (
        19,
        "MainThreadDocumentContentProviders",
        "MainThreadDocumentContentProviders",
    ),
    (20, "MainThreadTextEditors", "MainThreadTextEditors"),
    (21, "MainThreadEditorInsets", "MainThreadEditorInsets"),
    (22, "MainThreadEditorTabs", "MainThreadEditorTabs"),
    (23, "MainThreadErrors", "MainThreadErrors"),
    (24, "MainThreadTreeViews", "MainThreadTreeViews"),
    (25, "MainThreadDownloadService", "MainThreadDownloadService"),
    (
        26,
        "MainThreadLanguageFeatures",
        "MainThreadLanguageFeatures",
    ),
    (27, "MainThreadLanguages", "MainThreadLanguages"),
    (28, "MainThreadLogger", "MainThreadLogger"),
    (29, "MainThreadMessageService", "MainThreadMessageService"),
    (30, "MainThreadOutputService", "MainThreadOutputService"),
    (31, "MainThreadProgress", "MainThreadProgress"),
    (32, "MainThreadQuickDiff", "MainThreadQuickDiff"),
    (
        33,
        "MainThreadAgentEditorComments",
        "MainThreadAgentEditorComments",
    ),
    (34, "MainThreadDocumentDiff", "MainThreadDocumentDiff"),
    (35, "MainThreadQuickOpen", "MainThreadQuickOpen"),
    (36, "MainThreadStatusBar", "MainThreadStatusBar"),
    (37, "MainThreadSecretState", "MainThreadSecretState"),
    (38, "MainThreadStorage", "MainThreadStorage"),
    (39, "MainThreadSpeech", "MainThreadSpeechProvider"),
    (40, "MainThreadTelemetry", "MainThreadTelemetry"),
    (
        41,
        "MainThreadMeteredConnection",
        "MainThreadMeteredConnection",
    ),
    (42, "MainThreadTerminalService", "MainThreadTerminalService"),
    (
        43,
        "MainThreadTerminalShellIntegration",
        "MainThreadTerminalShellIntegration",
    ),
    (44, "MainThreadWebviews", "MainThreadWebviews"),
    (45, "MainThreadWebviewPanels", "MainThreadWebviewPanels"),
    (46, "MainThreadWebviewViews", "MainThreadWebviewViews"),
    (47, "MainThreadCustomEditors", "MainThreadCustomEditors"),
    (48, "MainThreadUrls", "MainThreadUrls"),
    (49, "MainThreadUriOpeners", "MainThreadUriOpeners"),
    (
        50,
        "MainThreadProfileContentHandlers",
        "MainThreadProfileContentHandlers",
    ),
    (51, "MainThreadWorkspace", "MainThreadWorkspace"),
    (52, "MainThreadFileSystem", "MainThreadFileSystem"),
    (
        53,
        "MainThreadFileSystemEventService",
        "MainThreadFileSystemEventService",
    ),
    (
        54,
        "MainThreadExtensionService",
        "MainThreadExtensionService",
    ),
    (55, "MainThreadSCM", "MainThreadSCM"),
    (56, "MainThreadSearch", "MainThreadSearch"),
    (57, "MainThreadShare", "MainThreadShare"),
    (58, "MainThreadTask", "MainThreadTask"),
    (59, "MainThreadWindow", "MainThreadWindow"),
    (60, "MainThreadPower", "MainThreadPower"),
    (61, "MainThreadGitHub", "MainThreadGitHub"),
    (62, "MainThreadLabelService", "MainThreadLabelService"),
    (63, "MainThreadNotebook", "MainThreadNotebook"),
    (
        64,
        "MainThreadNotebookDocuments",
        "MainThreadNotebookDocumentsShape",
    ),
    (
        65,
        "MainThreadNotebookEditors",
        "MainThreadNotebookEditorsShape",
    ),
    (66, "MainThreadNotebookKernels", "MainThreadNotebookKernels"),
    (
        67,
        "MainThreadNotebookRenderers",
        "MainThreadNotebookRenderers",
    ),
    (68, "MainThreadInteractive", "MainThreadInteractive"),
    (69, "MainThreadTheming", "MainThreadTheming"),
    (70, "MainThreadTunnelService", "MainThreadTunnelService"),
    (71, "MainThreadManagedSockets", "MainThreadManagedSockets"),
    (
        72,
        "MainThreadBrowserTunnelProxy",
        "MainThreadBrowserTunnelProxy",
    ),
    (73, "MainThreadTimeline", "MainThreadTimeline"),
    (
        74,
        "MainThreadChatArtifactIntegrations",
        "MainThreadChatArtifactIntegrations",
    ),
    (75, "MainThreadTesting", "MainThreadTesting"),
    (76, "MainThreadLocalization", "MainThreadLocalizationShape"),
    (77, "MainThreadMcp", "MainThreadMcpShape"),
    (
        78,
        "MainThreadAiRelatedInformation",
        "MainThreadAiRelatedInformation",
    ),
    (
        79,
        "MainThreadAiEmbeddingVector",
        "MainThreadAiEmbeddingVector",
    ),
    (80, "MainThreadChatStatus", "MainThreadChatStatus"),
    (81, "MainThreadChatQuota", "MainThreadChatQuota"),
    (
        82,
        "MainThreadChatInputNotification",
        "MainThreadChatInputNotification",
    ),
    (
        83,
        "MainThreadAiSettingsSearch",
        "MainThreadAiSettingsSearch",
    ),
    (84, "MainThreadDataChannels", "MainThreadDataChannels"),
    (85, "MainThreadChatSessions", "MainThreadChatSessions"),
    (
        86,
        "MainThreadChatOutputRenderer",
        "MainThreadChatOutputRenderer",
    ),
    (87, "MainThreadChatContext", "MainThreadChatContext"),
    (88, "MainThreadChatDebug", "MainThreadChatDebug"),
    (89, "MainThreadBrowsers", "MainThreadBrowsers"),
    (
        90,
        "MainThreadRemoteAgentHosts",
        "MainThreadRemoteAgentHosts",
    ),
];

/// The readable proxy name behind a wire id, for logs and diagnostics.
pub(super) fn proxy_name(id: u8) -> &'static str {
    MAIN_THREAD_PROXIES
        .iter()
        .find(|(wire, _, _)| *wire == id)
        .map_or("MainThreadUnknown", |(_, name, _)| *name)
}

/// How the runtime answers a request it does not implement.
///
/// Every `MainThread*` proxy can be called by the extension host, but only a few
/// correspond to state this runtime owns. The rest is answered by a declared
/// policy so an activation never hangs on a promise that nothing resolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Response {
    /// Accept the message. Nothing renders it and nothing is claimed.
    Accepted,
    /// Answer as a dismissal: a session with no window has no answer to give.
    Dismissed,
    /// Answer with an empty collection, because nothing is registered.
    Empty,
    /// Fail with a typed RPC error carrying the reason below.
    Refused,
}

/// A `MainThread` method this runtime answers from policy rather than code.
pub(super) struct OutOfScope {
    /// Proxy the method belongs to, as named in [`MAIN_THREAD_PROXIES`].
    pub(super) proxy: &'static str,
    /// How the runtime answers it.
    pub(super) response: Response,
    /// Why that answer is the honest one, written to the extension host log.
    pub(super) reason: &'static str,
    /// The exact methods covered. Listing them keeps the policy reviewable and
    /// makes a method this runtime starts handling visible as a stale entry.
    pub(super) methods: &'static [&'static str],
}

/// Every recorded `MainThread` method the runtime does not implement.
///
/// Split by proxy and answer kind. Regenerating this table is mechanical, but
/// each entry states a decision, so it is reviewed by hand:
///
/// * `Accepted` covers registration and notification traffic that only creates
///   UI affordances. Accepting it lets an extension activate and keeps it from
///   waiting on a promise; nothing is claimed to be rendered.
/// * `Dismissed` covers prompts. A headless session has no user to ask, so the
///   answer is the one a user gives by closing the dialog.
/// * `Empty` covers list queries whose honest answer is "nothing registered".
/// * `Refused` covers work that cannot be faked: terminals, debug adapters,
///   webviews, notebooks, tasks, tests, tunnels, chat. It fails loudly instead
///   of pretending the work happened.
pub(super) const OUT_OF_SCOPE: &[OutOfScope] = &[
    // 1 MainThreadAuthentication
    OutOfScope {
        proxy: "MainThreadAuthentication",
        response: Response::Dismissed,
        reason: "sign-in needs an interactive window, which this runtime does not open",
        methods: &["$promptForClientRegistration"],
    },
    OutOfScope {
        proxy: "MainThreadAuthentication",
        response: Response::Accepted,
        reason: "authentication providers are registered so the extension activates; this runtime has no account UI to sign in with",
        methods: &[
            "$registerAuthenticationProvider",
            "$registerDynamicAuthenticationProvider",
            "$sendDidChangeDynamicProviderInfo",
            "$sendDidChangeSessions",
            "$unregisterAuthenticationProvider",
        ],
    },
    // 3 MainThreadLanguageModels
    OutOfScope {
        proxy: "MainThreadLanguageModels",
        response: Response::Accepted,
        reason: "chat models are registered for discovery; this runtime hosts no chat client to run a request",
        methods: &[
            "$cancelLanguageModelChatRequest",
            "$onLMProviderChange",
            "$registerFileIgnoreProvider",
            "$registerLanguageModelProvider",
            "$reportResponseDone",
            "$reportResponsePart",
            "$unregisterFileIgnoreProvider",
            "$unregisterProvider",
        ],
    },
    OutOfScope {
        proxy: "MainThreadLanguageModels",
        response: Response::Accepted,
        reason: "file-ignore queries answer `undefined`, which reads as not ignored",
        methods: &["$fileIsIgnored"],
    },
    OutOfScope {
        proxy: "MainThreadLanguageModels",
        response: Response::Refused,
        reason: "no chat client runs in this runtime",
        methods: &["$tryStartChatRequest"],
    },
    // 4 MainThreadEmbeddings
    OutOfScope {
        proxy: "MainThreadEmbeddings",
        response: Response::Refused,
        reason: "no embedding model host runs in this runtime",
        methods: &["$computeEmbeddings"],
    },
    OutOfScope {
        proxy: "MainThreadEmbeddings",
        response: Response::Accepted,
        reason: "embedding providers are registered; no model is loaded to compute an embedding",
        methods: &["$registerEmbeddingProvider", "$unregisterEmbeddingProvider"],
    },
    // 5 MainThreadChatAgents2
    OutOfScope {
        proxy: "MainThreadChatAgents2",
        response: Response::Accepted,
        reason: "chat participants are registered; this runtime renders no chat surface",
        methods: &[
            "$onDidChangeCustomizations",
            "$onDidChangePromptFiles",
            "$registerAgent",
            "$registerChatParticipantDetectionProvider",
            "$registerChatSessionCustomizationProvider",
            "$registerPromptFileProvider",
            "$transferActiveChatSession",
            "$unregisterChatParticipantDetectionProvider",
            "$unregisterChatSessionCustomizationProvider",
            "$unregisterPromptFileProvider",
        ],
    },
    // 6 MainThreadCodeMapper
    OutOfScope {
        proxy: "MainThreadCodeMapper",
        response: Response::Accepted,
        reason: "code-mapper providers are registered; no mapping request is ever issued",
        methods: &[
            "$handleProgress",
            "$registerCodeMapperProvider",
            "$unregisterCodeMapperProvider",
        ],
    },
    // 7 MainThreadLanguageModelTools
    OutOfScope {
        proxy: "MainThreadLanguageModelTools",
        response: Response::Accepted,
        reason: "language model tools are registered; no agent invokes them",
        methods: &[
            "$acceptToolProgress",
            "$registerTool",
            "$registerToolWithDefinition",
            "$unregisterTool",
        ],
    },
    OutOfScope {
        proxy: "MainThreadLanguageModelTools",
        response: Response::Refused,
        reason: "token counting needs the model it would count for",
        methods: &["$countTokensForInvocation"],
    },
    OutOfScope {
        proxy: "MainThreadLanguageModelTools",
        response: Response::Refused,
        reason: "tool invocation needs a language model client, which this runtime does not host",
        methods: &["$invokeTool"],
    },
    // 8 MainThreadGitExtension
    OutOfScope {
        proxy: "MainThreadGitExtension",
        response: Response::Accepted,
        reason: "repository change notifications are accepted; no git extension host consumes them",
        methods: &["$onDidChangeRepository"],
    },
    // 14 MainThreadDebugService
    OutOfScope {
        proxy: "MainThreadDebugService",
        response: Response::Accepted,
        reason: "debug adapters and configurations are registered; this runtime never starts a session",
        methods: &[
            "$acceptDAError",
            "$acceptDAExit",
            "$acceptDAMessage",
            "$registerBreakpoints",
            "$registerDebugAdapterDescriptorFactory",
            "$registerDebugConfigurationProvider",
            "$registerDebugTypes",
            "$registerDebugVisualizer",
            "$registerDebugVisualizerTree",
            "$sessionCached",
            "$unregisterBreakpoints",
            "$unregisterDebugAdapterDescriptorFactory",
            "$unregisterDebugConfigurationProvider",
            "$unregisterDebugVisualizer",
            "$unregisterDebugVisualizerTree",
        ],
    },
    OutOfScope {
        proxy: "MainThreadDebugService",
        response: Response::Refused,
        reason: "no debug adapter host runs in this runtime",
        methods: &["$startDebugging"],
    },
    OutOfScope {
        proxy: "MainThreadDebugService",
        response: Response::Refused,
        reason: "no debug session host runs in this runtime",
        methods: &["$stopDebugging"],
    },
    // 15 MainThreadDecorations
    OutOfScope {
        proxy: "MainThreadDecorations",
        response: Response::Accepted,
        reason: "decoration providers are registered; no editor asks them for decorations",
        methods: &[
            "$onDidChange",
            "$registerDecorationProvider",
            "$unregisterDecorationProvider",
        ],
    },
    // 26 MainThreadLanguageFeatures
    OutOfScope {
        proxy: "MainThreadLanguageFeatures",
        response: Response::Accepted,
        reason: "language feature providers are registered; no editor requests them, because the runtime has no diff or completion UI",
        methods: &[
            "$emitCodeLensEvent",
            "$emitDocumentRangeSemanticTokensEvent",
            "$emitDocumentSemanticTokensEvent",
            "$emitFoldingRangeEvent",
            "$emitInlayHintsEvent",
            "$emitInlineCompletionModelInfoChange",
            "$emitInlineCompletionProviderOptionsChange",
            "$emitInlineCompletionsChange",
            "$emitInlineValuesEvent",
            "$registerCallHierarchyProvider",
            "$registerCodeActionSupport",
            "$registerCodeLensSupport",
            "$registerCompletionsProvider",
            "$registerDeclarationSupport",
            "$registerDefinitionSupport",
            "$registerDocumentColorProvider",
            "$registerDocumentFormattingSupport",
            "$registerDocumentHighlightProvider",
            "$registerDocumentLinkProvider",
            "$registerDocumentOnDropEditProvider",
            "$registerDocumentRangeSemanticTokensProvider",
            "$registerDocumentSemanticTokensProvider",
            "$registerDocumentSymbolProvider",
            "$registerEvaluatableExpressionProvider",
            "$registerFoldingRangeProvider",
            "$registerHoverProvider",
            "$registerImplementationSupport",
            "$registerInlayHintsProvider",
            "$registerInlineCompletionsSupport",
            "$registerInlineValuesProvider",
            "$registerLinkedEditingRangeProvider",
            "$registerMultiDocumentHighlightProvider",
            "$registerNavigateTypeSupport",
            "$registerNewSymbolNamesProvider",
            "$registerOnTypeFormattingSupport",
            "$registerPasteEditProvider",
            "$registerRangeFormattingSupport",
            "$registerReferenceSupport",
            "$registerRenameSupport",
            "$registerSelectionRangeProvider",
            "$registerSignatureHelpProvider",
            "$registerStructuralDiffProvider",
            "$registerTypeDefinitionSupport",
            "$registerTypeHierarchyProvider",
            "$setLanguageConfiguration",
            "$unregister",
        ],
    },
    // 30 MainThreadOutputService
    OutOfScope {
        proxy: "MainThreadOutputService",
        response: Response::Accepted,
        reason: "test run configuration is recorded; no test explorer applies it",
        methods: &["$updateTestRunConfig"],
    },
    // 31 MainThreadProgress
    OutOfScope {
        proxy: "MainThreadProgress",
        response: Response::Dismissed,
        reason: "a client secret prompt needs an interactive window",
        methods: &["$promptForResourceClientSecret"],
    },
    // 32 MainThreadQuickDiff
    OutOfScope {
        proxy: "MainThreadQuickDiff",
        response: Response::Accepted,
        reason: "quick diff providers are registered; no editor shows a diff gutter",
        methods: &[
            "$createSourceControlDiffInformation",
            "$registerQuickDiffProvider",
            "$unregisterQuickDiffProvider",
        ],
    },
    // 33 MainThreadAgentEditorComments
    OutOfScope {
        proxy: "MainThreadAgentEditorComments",
        response: Response::Refused,
        reason: "agent editor comments need an editor widget",
        methods: &["$createAgentEditorComments"],
    },
    // 34 MainThreadDocumentDiff
    OutOfScope {
        proxy: "MainThreadDocumentDiff",
        response: Response::Refused,
        reason: "the runtime does not compute document diffs",
        methods: &["$computeDocumentDiff"],
    },
    // 38 MainThreadStorage
    OutOfScope {
        proxy: "MainThreadStorage",
        response: Response::Accepted,
        reason: "storage keys registered for sync have no sync service to reach",
        methods: &["$registerExtensionStorageKeysToSync"],
    },
    // 39 MainThreadSpeech
    OutOfScope {
        proxy: "MainThreadSpeech",
        response: Response::Accepted,
        reason: "speech providers are registered; this runtime has no synthesis or recognition engine",
        methods: &[
            "$emitKeywordRecognitionEvent",
            "$emitSpeechToTextEvent",
            "$emitTextToSpeechEvent",
            "$registerProvider",
            "$registerVoiceLiveSessionProvider",
            "$unregisterProvider",
        ],
    },
    // 42 MainThreadTerminalService
    OutOfScope {
        proxy: "MainThreadTerminalService",
        response: Response::Accepted,
        reason: "terminal providers and process notifications are accepted; the runtime never launches a shell, so no process exists to report",
        methods: &[
            "$registerCompletionProvider",
            "$registerProcessSupport",
            "$registerProfileProvider",
            "$registerQuickFixProvider",
            "$sendProcessExit",
            "$sendProcessProperty",
            "$sendProcessReady",
            "$setEnvironmentVariableCollection",
            "$startLinkProvider",
            "$stopLinkProvider",
            "$unregisterCompletionProvider",
            "$unregisterProfileProvider",
            "$unregisterQuickFixProvider",
        ],
    },
    // 44 MainThreadWebviews
    OutOfScope {
        proxy: "MainThreadWebviews",
        response: Response::Accepted,
        reason: "webview options are accepted; no renderer applies them",
        methods: &["$setOptions"],
    },
    // 45 MainThreadWebviewPanels
    OutOfScope {
        proxy: "MainThreadWebviewPanels",
        response: Response::Refused,
        reason: "a webview panel needs a renderer, which this runtime does not have",
        methods: &["$createWebviewPanel"],
    },
    OutOfScope {
        proxy: "MainThreadWebviewPanels",
        response: Response::Accepted,
        reason: "webview serializers are registered; no panel is ever created",
        methods: &["$registerSerializer", "$unregisterSerializer"],
    },
    // 46 MainThreadWebviewViews
    OutOfScope {
        proxy: "MainThreadWebviewViews",
        response: Response::Accepted,
        reason: "webview view providers are registered; no sidebar exists to host the view",
        methods: &[
            "$registerWebviewViewProvider",
            "$unregisterWebviewViewProvider",
        ],
    },
    // 47 MainThreadCustomEditors
    OutOfScope {
        proxy: "MainThreadCustomEditors",
        response: Response::Accepted,
        reason: "custom editor providers are registered; no editor surface routes a document to them",
        methods: &[
            "$onContentChange",
            "$onDidChangeCustomEditorOutline",
            "$onDidChangeCustomTextEditorSelection",
            "$onDidEdit",
            "$registerCustomEditorProvider",
            "$registerTextEditorProvider",
            "$unregisterEditorProvider",
        ],
    },
    // 49 MainThreadUriOpeners
    OutOfScope {
        proxy: "MainThreadUriOpeners",
        response: Response::Accepted,
        reason: "uri openers are registered; external schemes have no OS integration here",
        methods: &["$registerUriOpener", "$unregisterUriOpener"],
    },
    // 50 MainThreadProfileContentHandlers
    OutOfScope {
        proxy: "MainThreadProfileContentHandlers",
        response: Response::Accepted,
        reason: "profile content handlers are registered; this runtime has no profile service",
        methods: &[
            "$registerProfileContentHandler",
            "$unregisterProfileContentHandler",
        ],
    },
    // 51 MainThreadWorkspace
    OutOfScope {
        proxy: "MainThreadWorkspace",
        response: Response::Accepted,
        reason: "workspace providers are registered; the runtime resolves canonical uris and edit session identities itself",
        methods: &[
            "$registerCanonicalUriProvider",
            "$registerEditSessionIdentityProvider",
            "$unregisterCanonicalUriProvider",
        ],
    },
    // 52 MainThreadFileSystem
    OutOfScope {
        proxy: "MainThreadFileSystem",
        response: Response::Accepted,
        reason: "file system change notifications and provider teardown are accepted; the runtime serves the local disk itself",
        methods: &["$onFileSystemChange", "$unregisterProvider"],
    },
    // 56 MainThreadSearch
    OutOfScope {
        proxy: "MainThreadSearch",
        response: Response::Accepted,
        reason: "search providers are registered; the runtime answers searches from the filesystem instead of delegating",
        methods: &[
            "$handleFileMatch",
            "$handleKeywordResult",
            "$handleTextMatch",
            "$registerAITextSearchProvider",
            "$registerFileSearchProvider",
            "$registerTextSearchProvider",
            "$unregisterProvider",
        ],
    },
    // 57 MainThreadShare
    OutOfScope {
        proxy: "MainThreadShare",
        response: Response::Accepted,
        reason: "share providers are registered; this runtime has no share target",
        methods: &["$registerShareProvider", "$unregisterShareProvider"],
    },
    // 58 MainThreadTask
    OutOfScope {
        proxy: "MainThreadTask",
        response: Response::Refused,
        reason: "a task id is only meaningful with a task runner",
        methods: &["$createTaskId"],
    },
    OutOfScope {
        proxy: "MainThreadTask",
        response: Response::Empty,
        reason: "no task provider runs in this runtime, so the task list is empty",
        methods: &["$fetchTasks"],
    },
    OutOfScope {
        proxy: "MainThreadTask",
        response: Response::Accepted,
        reason: "task providers and task systems are registered; the runtime runs no task process",
        methods: &[
            "$registerSupportedExecutions",
            "$registerTaskProvider",
            "$registerTaskSystem",
            "$unregisterTaskProvider",
        ],
    },
    OutOfScope {
        proxy: "MainThreadTask",
        response: Response::Refused,
        reason: "no task process is running",
        methods: &["$terminateTask"],
    },
    // 62 MainThreadLabelService
    OutOfScope {
        proxy: "MainThreadLabelService",
        response: Response::Accepted,
        reason: "resource label formatters are registered; nothing renders a resource label",
        methods: &[
            "$registerResourceLabelFormatter",
            "$unregisterResourceLabelFormatter",
        ],
    },
    // 63 MainThreadNotebook
    OutOfScope {
        proxy: "MainThreadNotebook",
        response: Response::Accepted,
        reason: "notebook serializers and cell status providers are registered; no notebook UI exists",
        methods: &[
            "$emitCellStatusBarEvent",
            "$registerNotebookCellStatusBarItemProvider",
            "$registerNotebookSerializer",
            "$unregisterNotebookCellStatusBarItemProvider",
            "$unregisterNotebookSerializer",
        ],
    },
    // 64 MainThreadNotebookDocuments
    OutOfScope {
        proxy: "MainThreadNotebookDocuments",
        response: Response::Refused,
        reason: "creating a notebook needs a notebook document host",
        methods: &["$tryCreateNotebook"],
    },
    OutOfScope {
        proxy: "MainThreadNotebookDocuments",
        response: Response::Refused,
        reason: "opening a notebook needs a notebook document host",
        methods: &["$tryOpenNotebook"],
    },
    // 65 MainThreadNotebookEditors
    OutOfScope {
        proxy: "MainThreadNotebookEditors",
        response: Response::Refused,
        reason: "showing a notebook needs a notebook editor",
        methods: &["$tryShowNotebookDocument"],
    },
    // 66 MainThreadNotebookKernels
    OutOfScope {
        proxy: "MainThreadNotebookKernels",
        response: Response::Accepted,
        reason: "notebook kernels and executions are recorded; no notebook runs them",
        methods: &[
            "$addKernel",
            "$addKernelDetectionTask",
            "$addKernelSourceActionProvider",
            "$beginNotebookExecution",
            "$completeNotebookExecution",
            "$emitNotebookKernelSourceActionsChangeEvent",
            "$postMessage",
            "$receiveVariable",
            "$removeKernel",
            "$removeKernelDetectionTask",
            "$removeKernelSourceActionProvider",
            "$updateKernel",
            "$updateNotebookPriority",
            "$variablesUpdated",
        ],
    },
    OutOfScope {
        proxy: "MainThreadNotebookKernels",
        response: Response::Refused,
        reason: "no notebook execution host runs in this runtime",
        methods: &["$createNotebookExecution"],
    },
    // 67 MainThreadNotebookRenderers
    OutOfScope {
        proxy: "MainThreadNotebookRenderers",
        response: Response::Accepted,
        reason: "notebook renderer messages have no notebook output to reach",
        methods: &["$postMessage"],
    },
    // 70 MainThreadTunnelService
    OutOfScope {
        proxy: "MainThreadTunnelService",
        response: Response::Accepted,
        reason: "tunnel providers and port attributes are registered; the runtime forwards no ports",
        methods: &[
            "$closeTunnel",
            "$hasTunnelProvider",
            "$registerPortsAttributesProvider",
            "$setCandidateFilter",
            "$setCandidatePortSource",
            "$setTunnelProvider",
            "$startSendingCommandEvents",
            "$startSendingDataEvents",
            "$stopSendingCommandEvents",
            "$stopSendingDataEvents",
            "$unregisterPortsAttributesProvider",
        ],
    },
    OutOfScope {
        proxy: "MainThreadTunnelService",
        response: Response::Empty,
        reason: "no tunnel provider runs, so no tunnel is open",
        methods: &["$getTunnels"],
    },
    OutOfScope {
        proxy: "MainThreadTunnelService",
        response: Response::Refused,
        reason: "opening a tunnel needs a forwarding host",
        methods: &["$openTunnel"],
    },
    // 71 MainThreadManagedSockets
    OutOfScope {
        proxy: "MainThreadManagedSockets",
        response: Response::Accepted,
        reason: "socket factories are registered; the runtime opens no managed socket",
        methods: &[
            "$onDidManagedSocketClose",
            "$onDidManagedSocketEnd",
            "$onDidManagedSocketHaveData",
            "$registerSocketFactory",
            "$unregisterSocketFactory",
        ],
    },
    // 73 MainThreadTimeline
    OutOfScope {
        proxy: "MainThreadTimeline",
        response: Response::Accepted,
        reason: "timeline providers are registered; no view lists timeline entries",
        methods: &[
            "$emitTimelineChangeEvent",
            "$emitWorkspaceTimelineChangeEvent",
            "$logResolveTreeNodeFailure",
            "$refresh",
            "$registerTimelineProvider",
            "$registerWorkspaceTimelineProvider",
            "$setBadge",
            "$setMessage",
            "$setTitle",
            "$unregisterTimelineProvider",
            "$unregisterWorkspaceTimelineProvider",
        ],
    },
    OutOfScope {
        proxy: "MainThreadTimeline",
        response: Response::Refused,
        reason: "revealing a timeline entry needs a timeline view",
        methods: &["$reveal"],
    },
    // 74 MainThreadChatArtifactIntegrations
    OutOfScope {
        proxy: "MainThreadChatArtifactIntegrations",
        response: Response::Refused,
        reason: "chat artifact automations need a chat client",
        methods: &[
            "$disableAutomation",
            "$reconcileAutomationRun",
            "$runAutomation",
            "$writeAutomationState",
        ],
    },
    OutOfScope {
        proxy: "MainThreadChatArtifactIntegrations",
        response: Response::Accepted,
        reason: "artifact integrations are registered; no chat surface consumes them",
        methods: &[
            "$onDidChangeDetails",
            "$onDidChangeIntegration",
            "$onDidChangeProvider",
            "$registerProvider",
            "$unregisterProvider",
            "$updateChatSessionItemControllerCapabilities",
        ],
    },
    // 75 MainThreadTesting
    OutOfScope {
        proxy: "MainThreadTesting",
        response: Response::Accepted,
        reason: "test controllers are registered; the runtime runs no test host",
        methods: &[
            "$disposeLinkPresentationWatcher",
            "$finishedExtensionTestRun",
            "$markTestRetired",
            "$publishDiff",
            "$registerTestController",
            "$startedExtensionTestRun",
            "$unregisterTestController",
            "$updateController",
        ],
    },
    OutOfScope {
        proxy: "MainThreadTesting",
        response: Response::Refused,
        reason: "coverage is produced by a test run, which never happens here",
        methods: &["$getCoverageDetails"],
    },
    OutOfScope {
        proxy: "MainThreadTesting",
        response: Response::Refused,
        reason: "running tests needs the test host this runtime does not run",
        methods: &["$runTests"],
    },
    // 76 MainThreadLocalization
    OutOfScope {
        proxy: "MainThreadLocalization",
        response: Response::Accepted,
        reason: "no built-in localization bundle ships with this runtime",
        methods: &["$fetchBuiltInBundleUri", "$fetchBundleContents"],
    },
    // 77 MainThreadMcp
    OutOfScope {
        proxy: "MainThreadMcp",
        response: Response::Accepted,
        reason: "mcp collections are recorded; this runtime starts no mcp server",
        methods: &["$deleteMcpCollection", "$upsertMcpCollection"],
    },
    // 78 MainThreadAiRelatedInformation
    OutOfScope {
        proxy: "MainThreadAiRelatedInformation",
        response: Response::Empty,
        reason: "no provider answers without an ai surface",
        methods: &["$getAiRelatedInformation"],
    },
    OutOfScope {
        proxy: "MainThreadAiRelatedInformation",
        response: Response::Accepted,
        reason: "ai related-information providers are registered; no ai surface asks them",
        methods: &[
            "$registerAiRelatedInformationProvider",
            "$unregisterAiRelatedInformationProvider",
        ],
    },
    // 79 MainThreadAiEmbeddingVector
    OutOfScope {
        proxy: "MainThreadAiEmbeddingVector",
        response: Response::Accepted,
        reason: "embedding vector providers are registered; no vector index is built",
        methods: &[
            "$registerAiEmbeddingVectorProvider",
            "$unregisterAiEmbeddingVectorProvider",
        ],
    },
    // 81 MainThreadChatQuota
    OutOfScope {
        proxy: "MainThreadChatQuota",
        response: Response::Accepted,
        reason: "quotas are recorded; no chat client displays them",
        methods: &["$updateQuotas"],
    },
    // 82 MainThreadChatInputNotification
    OutOfScope {
        proxy: "MainThreadChatInputNotification",
        response: Response::Accepted,
        reason: "chat input notifications are recorded; no chat input exists",
        methods: &["$disposeNotification", "$setNotification"],
    },
    // 83 MainThreadAiSettingsSearch
    OutOfScope {
        proxy: "MainThreadAiSettingsSearch",
        response: Response::Accepted,
        reason: "ai settings search providers are registered; no settings editor queries them",
        methods: &[
            "$handleSearchResult",
            "$registerAiSettingsSearchProvider",
            "$unregisterAiSettingsSearchProvider",
        ],
    },
    // 84 MainThreadDataChannels
    OutOfScope {
        proxy: "MainThreadDataChannels",
        response: Response::Accepted,
        reason: "link presentation providers are registered; no chat surface renders links",
        methods: &[
            "$acceptLinkPresentationProviderData",
            "$createLinkPresentationWatcher",
            "$registerLinkPresentationProvider",
            "$unregisterLinkPresentationProvider",
        ],
    },
    // 85 MainThreadChatSessions
    OutOfScope {
        proxy: "MainThreadChatSessions",
        response: Response::Accepted,
        reason: "chat session providers are registered; no chat surface consumes them",
        methods: &[
            "$addOrUpdateChatSessionItem",
            "$handleProgressChunk",
            "$handleProgressComplete",
            "$onDidChangeChatSessionOptions",
            "$onDidChangeChatSessionProviderOptions",
            "$onDidCommitChatSessionItem",
            "$registerChatSessionContentProvider",
            "$registerChatSessionItemController",
            "$unregisterChatSessionContentProvider",
            "$unregisterChatSessionItemController",
            "$updateChatSessionInputState",
        ],
    },
    OutOfScope {
        proxy: "MainThreadChatSessions",
        response: Response::Refused,
        reason: "chat anchors need a chat widget",
        methods: &["$handleAnchorResolve"],
    },
    // 86 MainThreadChatOutputRenderer
    OutOfScope {
        proxy: "MainThreadChatOutputRenderer",
        response: Response::Accepted,
        reason: "chat output renderers are registered; no chat surface renders output",
        methods: &[
            "$registerChatOutputRenderer",
            "$unregisterChatOutputRenderer",
        ],
    },
    // 87 MainThreadChatContext
    OutOfScope {
        proxy: "MainThreadChatContext",
        response: Response::Accepted,
        reason: "chat context providers are registered; no chat surface requests context",
        methods: &[
            "$registerChatExplicitContextProvider",
            "$registerChatResourceContextProvider",
            "$registerChatWorkspaceContextProvider",
            "$unregisterChatContextProvider",
            "$updateWorkspaceContextItems",
        ],
    },
    // 88 MainThreadChatDebug
    OutOfScope {
        proxy: "MainThreadChatDebug",
        response: Response::Accepted,
        reason: "chat debug logs are recorded; no chat surface displays them",
        methods: &[
            "$acceptChatDebugEvent",
            "$registerChatDebugLogProvider",
            "$releaseClient",
            "$unregisterChatDebugLogProvider",
        ],
    },
    // 89 MainThreadBrowsers
    OutOfScope {
        proxy: "MainThreadBrowsers",
        response: Response::Refused,
        reason: "opening a browser tab needs a browser host",
        methods: &["$openBrowserTab"],
    },
    // 90 MainThreadRemoteAgentHosts
    OutOfScope {
        proxy: "MainThreadRemoteAgentHosts",
        response: Response::Accepted,
        reason: "remote agent hosts are registered; the runtime connects to none",
        methods: &["$registerRemoteAgentHost", "$unregisterRemoteAgentHost"],
    },
    // entries: 76 methods: 291
    OutOfScope {
        proxy: "MainThreadSCM",
        response: Response::Accepted,
        reason: "source control state is pushed to a view this runtime does not render, so no explorer lists the resources",
        methods: &[
            "$registerGroups",
            "$registerSourceControl",
            "$setInputBoxEnablement",
            "$setInputBoxVisibility",
            "$updateGroup",
            "$updateSourceControl",
        ],
    },
];

/// The declared answer for one request, if the runtime has one.
pub(super) fn policy(id: u8, method: &str) -> Option<&'static OutOfScope> {
    let proxy = proxy_name(id);
    OUT_OF_SCOPE
        .iter()
        .find(|entry| entry.proxy == proxy && entry.methods.contains(&method))
}

/// The recorded surface, as `(id, proxy, method)` triples.
///
/// The fixture is the static half of the completeness gate: the audit tool
/// derives it from the pinned host bundle. The integration test adds the
/// dynamic half by asserting every request the host actually sent is recorded.
#[cfg(test)]
pub(super) fn recorded_entries() -> Vec<(u8, String, String)> {
    include_str!("../../tests/fixtures/vscode-mainthread-surface.txt")
        .lines()
        .filter(|line| !line.trim_start().starts_with('#') && !line.trim().is_empty())
        .map(|line| {
            let mut parts = line.split_whitespace();
            let id: u8 = parts.next().expect("id").parse().expect("numeric id");
            let proxy = parts.next().expect("proxy").to_string();
            let method = parts.next().expect("method").to_string();
            (id, proxy, method)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    const ANSWERING_SOURCES: &[&str] = &[
        include_str!("../vscode.rs"),
        include_str!("workspace.rs"),
        include_str!("surface.rs"),
        include_str!("workbench.rs"),
        include_str!("edits.rs"),
        include_str!("secrets.rs"),
    ];

    use super::recorded_entries as surface;

    /// Whether a handler names this method as a match arm or a comparison.
    ///
    /// The check is textual on purpose: it is a review aid, not a type system.
    /// A method is answered when a handler line mentions it next to `=>`, `==`
    /// or `!=`, which is how every dispatch in this module is written.
    fn answered_by_code(method: &str) -> bool {
        let needle = format!("\"{method}\"");
        ANSWERING_SOURCES.iter().any(|source| {
            source.lines().any(|line| {
                line.contains(&needle)
                    && (line.contains("=>") || line.contains("==") || line.contains("!="))
            })
        })
    }

    #[test]
    fn every_proxy_id_is_unique_and_named() {
        let ids: BTreeSet<u8> = MAIN_THREAD_PROXIES.iter().map(|(id, _, _)| *id).collect();
        assert_eq!(ids.len(), MAIN_THREAD_PROXIES.len(), "duplicate proxy id");
        for (id, name, shape) in MAIN_THREAD_PROXIES {
            assert_eq!(proxy_name(*id), *name);
            assert!(!shape.is_empty());
        }
        assert_eq!(proxy_name(200), "MainThreadUnknown");
    }

    #[test]
    fn recorded_surface_names_match_the_proxy_table() {
        for (id, proxy, method) in surface() {
            assert!(
                method.starts_with('$'),
                "{proxy}.{method} is not an RPC method"
            );
            assert_eq!(
                proxy_name(id),
                proxy,
                "fixture and proxy table disagree about id {id}"
            );
        }
    }

    #[test]
    fn every_recorded_method_is_answered_or_declared() {
        let mut missing = Vec::new();
        for (id, proxy, method) in surface() {
            if answered_by_code(&method) || policy(id, &method).is_some() {
                continue;
            }
            missing.push(format!("{proxy}.{method}"));
        }
        assert!(
            missing.is_empty(),
            "these MainThread methods have no handler and no declared policy: {missing:#?}"
        );
    }

    #[test]
    fn declared_methods_are_on_the_recorded_surface() {
        let recorded: BTreeSet<(String, String)> = surface()
            .into_iter()
            .map(|(_, proxy, method)| (proxy, method))
            .collect();
        for entry in OUT_OF_SCOPE {
            assert!(
                MAIN_THREAD_PROXIES
                    .iter()
                    .any(|(_, name, _)| *name == entry.proxy),
                "{} is not a proxy in the pinned host",
                entry.proxy
            );
            for method in entry.methods {
                assert!(
                    recorded.contains(&(entry.proxy.to_string(), (*method).to_string())),
                    "{}.{method} is declared but the pinned host never calls it",
                    entry.proxy
                );
            }
        }
    }

    #[test]
    fn declared_methods_are_not_also_answered_by_code() {
        for entry in OUT_OF_SCOPE {
            for method in entry.methods {
                assert!(
                    !answered_by_code(method),
                    "{}.{method} has a handler and a declared policy; drop the stale declaration",
                    entry.proxy
                );
            }
        }
    }

    #[test]
    fn declared_entries_are_unique_and_explained() {
        let mut seen = BTreeSet::new();
        for entry in OUT_OF_SCOPE {
            assert!(
                !entry.reason.trim().is_empty(),
                "{} needs a reason",
                entry.proxy
            );
            assert!(
                !entry.methods.is_empty(),
                "{} declares no methods",
                entry.proxy
            );
            for method in entry.methods {
                assert!(
                    seen.insert((entry.proxy, *method)),
                    "{}.{method} is declared twice",
                    entry.proxy
                );
            }
        }
    }

    #[test]
    fn every_declared_proxy_explains_its_absence() {
        for entry in OUT_OF_SCOPE {
            if entry.response == Response::Refused {
                assert!(
                    entry.reason.len() > 20,
                    "{} is refused with a reason too terse to diagnose: {}",
                    entry.proxy,
                    entry.reason
                );
            }
        }
    }
}
