# Types extensions implement, extend or construct
-keep class eu.kanade.tachiyomi.source.Source { public protected *; }
-keep class eu.kanade.tachiyomi.source.Source$DefaultImpls { public protected *; }
-keep class eu.kanade.tachiyomi.source.CatalogueSource { public protected *; }
-keep class eu.kanade.tachiyomi.source.CatalogueSource$DefaultImpls { public protected *; }
-keep class eu.kanade.tachiyomi.source.ConfigurableSource { public protected *; }
-keep class eu.kanade.tachiyomi.source.SourceFactory { public protected *; }
-keep class eu.kanade.tachiyomi.source.UnmeteredSource { public protected *; }
-keep class eu.kanade.tachiyomi.source.model.Filter { public protected *; }
-keep class eu.kanade.tachiyomi.source.model.Filter$* { public protected *; }
-keep class eu.kanade.tachiyomi.source.model.FilterList { public protected *; }
-keep class eu.kanade.tachiyomi.source.model.MangasPage { public protected *; }
-keep class eu.kanade.tachiyomi.source.model.Page { public protected *; }
-keep class eu.kanade.tachiyomi.source.model.SChapter { public protected *; }
-keep class eu.kanade.tachiyomi.source.model.SChapter$Companion { public protected *; }
-keep class eu.kanade.tachiyomi.source.model.SManga { public protected *; }
-keep class eu.kanade.tachiyomi.source.model.SManga$Companion { public protected *; }
-keep class eu.kanade.tachiyomi.source.model.SMangaUpdate { public protected *; }
-keep class eu.kanade.tachiyomi.source.model.UpdateStrategy { public protected *; }
-keep class eu.kanade.tachiyomi.source.online.HttpSource { public protected *; }
-keep class eu.kanade.tachiyomi.source.online.ParsedHttpSource { public protected *; }
# SY -->
-keep class eu.kanade.tachiyomi.source.PagePreviewSource { public protected *; }
-keep class eu.kanade.tachiyomi.source.PagePreviewPage { public protected *; }
-keep class eu.kanade.tachiyomi.source.PagePreviewInfo { public protected *; }
-keep class eu.kanade.tachiyomi.source.online.FollowsSource { public protected *; }
-keep class eu.kanade.tachiyomi.source.online.LoginSource { public protected *; }
-keep class eu.kanade.tachiyomi.source.online.MetadataSource { public protected *; }
-keep class eu.kanade.tachiyomi.source.online.NamespaceSource { public protected *; }
-keep class eu.kanade.tachiyomi.source.online.RandomMangaSource { public protected *; }
-keep class eu.kanade.tachiyomi.source.online.UrlImportableSource { public protected *; }
# SY <--
# KMK -->
# Extensions implement ResolvableSource (extensions-lib 1.5+) and return UriType objects
-keep class eu.kanade.tachiyomi.source.online.ResolvableSource { public protected *; }
-keep class eu.kanade.tachiyomi.source.online.UriType { public protected *; }
-keep class eu.kanade.tachiyomi.source.online.UriType$* { public protected *; }
# LoginSource implementers return these constants from twoFactorAuth
-keep class eu.kanade.tachiyomi.source.online.LoginSource$AuthSupport { public protected *; }
# Extensions implement the EhBasedSource marker, which the app only checks with `is`
-keep class eu.kanade.tachiyomi.source.online.all.EhBasedSource
# KMK <--

# Final classes and top-level functions extensions only call into
-keep class eu.kanade.tachiyomi.AppInfo { public protected *; }
-keep class eu.kanade.tachiyomi.network.HttpException { public protected *; }
-keep class eu.kanade.tachiyomi.network.JavaScriptEngine { public protected *; }
-keep class eu.kanade.tachiyomi.network.NetworkHelper { public protected *; }
-keep class eu.kanade.tachiyomi.network.OkHttpExtensionsKt { public protected *; }
-keep class eu.kanade.tachiyomi.network.RequestsKt { public protected *; }
-keep class eu.kanade.tachiyomi.network.interceptor.RateLimitInterceptorKt { public protected *; }
-keep class eu.kanade.tachiyomi.network.interceptor.SpecificHostRateLimitInterceptorKt { public protected *; }
-keep class eu.kanade.tachiyomi.util.JsoupExtensionsKt { public protected *; }
# KMK -->
# Batch 2 (verified against source): file-level helpers and nested
# types extensions bind against that were missing above.
# ConfigurableSourceKt: top-level preference helpers in ConfigurableSource.kt
# RxExtensionKt: RxJava adapters in RxExtension.kt
# SMangaKt: top-level SManga.copy() helper in SManga.kt
# ProgressListener: Page implements it; extensions raise progress through it
# Page$State$*: sealed status types nested in Page
-keep class eu.kanade.tachiyomi.source.ConfigurableSourceKt { public protected *; }
-keep class eu.kanade.tachiyomi.util.RxExtensionKt { public protected *; }
-keep class eu.kanade.tachiyomi.source.model.SMangaKt { public protected *; }
-keep class eu.kanade.tachiyomi.network.ProgressListener { public protected *; }
-keep class eu.kanade.tachiyomi.source.model.Page$State$* { public protected *; }
# KMK <--

-keep class exh.metadata.** { public protected *; }
