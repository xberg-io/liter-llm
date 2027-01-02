---
description: "Complete list of 383 supported LLM providers"
title: "Supported Providers"
---

Liter-llm supports **383 providers** out of the box. Route requests to any provider using the `provider/model` prefix convention -- for example, `openai/gpt-4o` routes to OpenAI and `anthropic/claude-3-opus` routes to Anthropic.

**[models.dev](https://models.dev) is the source of truth for model data.** The model catalog (models, pricing, token limits, modalities and capabilities) is generated from it, synced daily and never edited by hand. A release embeds the catalog it was built with; [catalog refresh](/guides/catalog-refresh/) can update a running process. Provider routes are reviewed by hand in [schemas/providers.json](https://github.com/xberg-io/liter-llm/blob/main/schemas/providers.json), which must serve every models.dev provider or list [why not](#modelsdev-providers).

**62 providers** are marked `required` in the `base_url` column. They have no built-in route: a request fails until you set `base_url`, and you pass the key in `api_key`.

| Provider | Prefix | `base_url` | Chat | Embeddings | Image | Audio | Moderation |
| --- | --- | :---: | :---: | :---: | :---: | :---: | :---: |
| 302.AI | `302ai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| 50X | `fiftyx/` | -- | :white_check_mark: | -- | -- | -- | -- |
| A2A | `a2a/` | required | :white_check_mark: | -- | -- | -- | -- |
| Abacus | `abacus/` | -- | :white_check_mark: | -- | -- | -- | -- |
| AbliteratedLLM | `abliteratedllm/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Abliteration | `abliteration/` | -- | :white_check_mark: | -- | -- | -- | -- |
| above.dev | `above/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Adaption | `adaption/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Adzuki AI | `adzuki/` | -- | :white_check_mark: | -- | -- | -- | -- |
| AgentRouter | `agentrouter/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Agnes AI | `agnes/` | -- | :white_check_mark: | -- | -- | -- | -- |
| AI Power Grid | `aipg/` | -- | :white_check_mark: | -- | -- | -- | -- |
| AI Stupid Level | `aistupidlevel/` | -- | :white_check_mark: | -- | -- | -- | -- |
| ai& | `aiand/` | -- | :white_check_mark: | -- | -- | -- | -- |
| AI/ML API | `aiml/` | -- | :white_check_mark: | :white_check_mark: | :white_check_mark: | -- | -- |
| AI21 | `ai21/` | -- | :white_check_mark: | -- | -- | -- | -- |
| AI21 Chat | `ai21_chat/` | -- | :white_check_mark: | -- | -- | -- | -- |
| AIGROW | `aigrow/` | -- | :white_check_mark: | -- | -- | -- | -- |
| AIHubMix | `aihubmix/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Aixy | `aixy/` | -- | :white_check_mark: | -- | -- | -- | -- |
| AKI.IO | `aki-io/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Alibaba (China) | `alibaba-cn/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Alibaba Coding Plan | `alibaba-coding-plan/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Alibaba Coding Plan (China) | `alibaba-coding-plan-cn/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Amazon Nova | `amazon_nova/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Ambient | `ambient/` | -- | :white_check_mark: | -- | -- | -- | -- |
| AMD Token Factory (China) | `amd/` | -- | :white_check_mark: | -- | -- | -- | -- |
| AMD Token Lab (Global) | `amd-tokenlab/` | -- | :white_check_mark: | -- | -- | -- | -- |
| AnonRouter | `anonrouter/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Anthropic | `anthropic/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Anthropic Text | `anthropic_text/` | required | :white_check_mark: | -- | -- | -- | -- |
| AnyAPI | `anyapi/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Apertis | `apertis/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| APIKO | `apiko/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Arcee | `arcee/` | -- | :white_check_mark: | -- | -- | -- | -- |
| AssemblyAI | `assemblyai/` | required | -- | -- | -- | -- | -- |
| Augure | `augure/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Auriko | `auriko/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Auto Router | `auto_router/` | required | :white_check_mark: | -- | -- | -- | -- |
| AWS - Bedrock | `bedrock/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| AWS - Bedrock Mantle | `bedrock_mantle/` | required | :white_check_mark: | -- | -- | -- | -- |
| AWS - Polly | `aws_polly/` | required | -- | -- | -- | :white_check_mark: | -- |
| AWS - Sagemaker | `sagemaker/` | required | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| AWS S3 Vectors | `s3_vectors/` | required | -- | -- | -- | -- | -- |
| Azure | `azure/` | -- | :white_check_mark: | :white_check_mark: | :white_check_mark: | :white_check_mark: | :white_check_mark: |
| Azure AI | `azure_ai/` | required | :white_check_mark: | :white_check_mark: | :white_check_mark: | :white_check_mark: | :white_check_mark: |
| Azure AI Document Intelligence | `azure_ai/doc-intelligence/` | required | -- | -- | -- | -- | -- |
| Azure AI Foundry Agents | `azure_ai/agents/` | required | :white_check_mark: | -- | -- | -- | -- |
| Azure Text | `azure_text/` | required | :white_check_mark: | -- | -- | :white_check_mark: | :white_check_mark: |
| Baseten | `baseten/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Bee by HEOSSI | `bee/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Berget.AI | `berget/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Black Forest Labs | `black_forest_labs/` | required | -- | -- | :white_check_mark: | -- | -- |
| Blue Claw | `blueclaw/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Boundless | `boundless/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Brave Search | `brave/` | -- | -- | -- | -- | -- | -- |
| Bumo Router | `bumo/` | -- | :white_check_mark: | -- | -- | -- | -- |
| BytePlus ModelArk | `byteplus/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Bytez | `bytez/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Cerebras | `cerebras/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Charity Engine | `charity_engine/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Charm Hyper | `hyper/` | -- | :white_check_mark: | -- | -- | -- | -- |
| ChatGPT Subscription | `chatgpt/` | required | :white_check_mark: | -- | -- | -- | -- |
| cheapaimodel | `cheapaimodel/` | -- | :white_check_mark: | -- | -- | -- | -- |
| CheapestToken | `cheapest-token/` | -- | :white_check_mark: | -- | -- | -- | -- |
| cheapllm.shop | `cheapllm/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Chutes | `chutes/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Clarifai | `clarifai/` | required | :white_check_mark: | -- | -- | -- | -- |
| Claudinio | `claudinio/` | -- | :white_check_mark: | -- | -- | -- | -- |
| ClinePass | `cline-pass/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Cloudflare AI Workers | `cloudflare/` | required | :white_check_mark: | -- | -- | -- | -- |
| Codestral | `codestral/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Cognition | `cognition/` | required | :white_check_mark: | -- | -- | -- | -- |
| Cohere | `cohere/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Cohere Chat | `cohere_chat/` | -- | :white_check_mark: | -- | -- | -- | -- |
| CometAPI | `cometapi/` | -- | :white_check_mark: | :white_check_mark: | :white_check_mark: | -- | -- |
| CommandCode | `commandcode/` | -- | :white_check_mark: | -- | -- | -- | -- |
| CompactifAI | `compactifai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Concentrate | `concentrate/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Confidential AI | `confidential-ai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| CoralBricks | `coralbricks/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Cortecs | `cortecs/` | -- | :white_check_mark: | -- | -- | -- | -- |
| CrossModel | `crossmodel/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Crusoe | `crusoe/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Cursor BYOK | `cursor/` | required | :white_check_mark: | -- | -- | -- | -- |
| Custom | `custom/` | required | :white_check_mark: | -- | -- | -- | -- |
| Custom OpenAI | `custom_openai/` | required | :white_check_mark: | -- | -- | :white_check_mark: | :white_check_mark: |
| Darkbloom | `darkbloom/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Dashscope | `dashscope/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Databricks | `databricks/` | required | :white_check_mark: | -- | -- | -- | -- |
| DataForSEO | `dataforseo/` | required | -- | -- | -- | -- | -- |
| DataRobot | `datarobot/` | required | :white_check_mark: | -- | -- | -- | -- |
| Deepgram | `deepgram/` | required | -- | -- | -- | -- | -- |
| DeepInfra | `deepinfra/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Deepseek | `deepseek/` | -- | :white_check_mark: | -- | -- | -- | -- |
| DevPass (LLM Gateway) | `llmgateway/` | -- | :white_check_mark: | -- | -- | -- | -- |
| DigitalOcean | `digitalocean/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Docker Model Runner | `docker_model_runner/` | -- | :white_check_mark: | -- | -- | -- | -- |
| DotHoosh | `dothoosh/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Doubleword | `doubleword/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| DuckDuckGo | `duckduckgo/` | -- | -- | -- | -- | -- | -- |
| Echo | `echo/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Eden AI | `edenai/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| ElevenLabs | `elevenlabs/` | required | -- | -- | -- | -- | -- |
| Empiriolabs | `empiriolabs/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Empower | `empower/` | required | :white_check_mark: | -- | -- | -- | -- |
| engy | `engy/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Entrim | `entrim/` | -- | :white_check_mark: | -- | -- | -- | -- |
| evroc | `evroc/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Exa AI | `exa_ai/` | -- | -- | -- | -- | -- | -- |
| Ezkielyna | `ezkielyna/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Fal AI | `fal_ai/` | required | -- | -- | -- | -- | -- |
| FastRouter | `fastrouter/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Featherless AI | `featherless_ai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Firecrawl | `firecrawl/` | -- | -- | -- | -- | -- | -- |
| Fireworks AI | `fireworks_ai/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Fortytwo | `fortytwo/` | -- | :white_check_mark: | -- | -- | -- | -- |
| FriendliAI | `friendliai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| FrogBot | `frogbot/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Galadriel | `galadriel/` | required | :white_check_mark: | -- | -- | -- | -- |
| GigaChat | `gigachat/` | required | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Gisoo | `gisoo/` | -- | :white_check_mark: | -- | -- | -- | -- |
| GitHub Copilot | `github_copilot/` | -- | :white_check_mark: | -- | -- | -- | -- |
| GitHub Models | `github/` | required | :white_check_mark: | -- | -- | -- | -- |
| GMI Cloud | `gmi/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Gnani AI | `gnani/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Google - Distributed Cloud (Gemini) | `gdc/` | required | :white_check_mark: | -- | -- | -- | -- |
| Google - Vertex AI | `vertex_ai/` | -- | :white_check_mark: | :white_check_mark: | :white_check_mark: | :white_check_mark: | -- |
| Google AI Studio - Gemini | `gemini/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Google PSE | `google_pse/` | -- | -- | -- | -- | -- | -- |
| GradientAI | `gradient_ai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| GraphN | `graphn/` | -- | :white_check_mark: | -- | -- | -- | -- |
| GreenPT | `greenpt/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Groq AI | `groq/` | -- | :white_check_mark: | -- | -- | :white_check_mark: | -- |
| Helicone | `helicone/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Heroku | `heroku/` | required | :white_check_mark: | -- | -- | -- | -- |
| Hetzner | `hetzner/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Hopper | `hopper/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Hosted VLLM | `hosted_vllm/` | required | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Huawei Cloud MAAS | `huawei-maas/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Hubris | `hubris/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Huggingface | `huggingface/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Hyperbolic | `hyperbolic/` | -- | :white_check_mark: | -- | -- | -- | -- |
| IBM - Watsonx.ai | `watsonx/` | required | :white_check_mark: | :white_check_mark: | -- | :white_check_mark: | -- |
| Impossibl | `impossibl/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Inception Labs | `inception/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Inceptron | `inceptron/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Inco | `inco/` | -- | :white_check_mark: | -- | -- | -- | -- |
| InferAll | `inferall/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Inference | `inference/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Inference APIs | `inferenceapis/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Inference Cooperative | `inference-coop/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Inferris | `inferris/` | -- | :white_check_mark: | -- | -- | -- | -- |
| InferX | `inferx/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Infinity | `infinity/` | required | -- | :white_check_mark: | -- | -- | -- |
| IO.NET | `io-net/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Isoquant | `isoquant/` | -- | :white_check_mark: | -- | -- | -- | -- |
| IteraCompute | `iteracompute/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Jalapeno Cloud | `jalapeno/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Jiekou.AI | `jiekou/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Jina AI | `jina_ai/` | -- | -- | :white_check_mark: | -- | -- | -- |
| JoinGonka | `joingonka/` | -- | :white_check_mark: | -- | -- | -- | -- |
| JZSTOKEN | `jzstoken/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Keln | `keln/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Kenari | `kenari/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Kilo Gateway | `kilo/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Kimi For Coding (kimi.ai) | `kimi-code-plan-global/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Kimi For Coding (kimi.com) | `kimi-code-plan-cn/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Kitani | `kitani/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Klavo AI | `klavo/` | -- | :white_check_mark: | -- | -- | -- | -- |
| KoRouter | `korouter/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Kosmik Compute | `kosmik/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Kunavo | `kunavo/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Lambda AI | `lambda_ai/` | required | :white_check_mark: | -- | -- | -- | -- |
| LangGraph | `langgraph/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Lemonade | `lemonade/` | -- | :white_check_mark: | -- | -- | -- | -- |
| LibertAI | `libertai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Linkup | `linkup/` | -- | -- | -- | -- | -- | -- |
| LiteLLM Proxy | `litellm_proxy/` | required | :white_check_mark: | :white_check_mark: | :white_check_mark: | -- | -- |
| LithosAI | `lithosai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| llama.cpp | `llamacpp/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Llamafile | `llamafile/` | -- | :white_check_mark: | -- | -- | -- | -- |
| LlamaGate | `llamagate/` | -- | :white_check_mark: | -- | -- | -- | -- |
| LLM Gateway | `llmgateway-providers/` | -- | :white_check_mark: | -- | -- | -- | -- |
| LLMTR | `llmtr/` | -- | :white_check_mark: | -- | -- | -- | -- |
| LM Studio | `lmstudio/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| LocalAI | `localai/` | -- | :white_check_mark: | :white_check_mark: | :white_check_mark: | :white_check_mark: | -- |
| Logits | `logits/` | -- | :white_check_mark: | -- | -- | -- | -- |
| LongCat | `longcat/` | -- | :white_check_mark: | -- | -- | -- | -- |
| LowRouter | `lowrouter/` | -- | :white_check_mark: | -- | -- | -- | -- |
| LucidQuery | `lucidquery/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Lyceum | `lyceum/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Mallard AI | `mallard/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Manus | `manus/` | required | :white_check_mark: | -- | -- | -- | -- |
| Maritalk | `maritalk/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Meganova | `meganova/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Melious | `melious/` | -- | :white_check_mark: | -- | -- | -- | -- |
| meraGPT | `meragpt/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Meta - Llama API | `meta_llama/` | required | :white_check_mark: | -- | -- | -- | -- |
| Meta - Model API | `meta/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Milvus | `milvus/` | required | -- | -- | -- | -- | -- |
| Minimax | `minimax/` | -- | :white_check_mark: | -- | -- | -- | -- |
| MiniMax (minimax.cn) | `minimax-cn/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Mistral AI API | `mistral/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Moark | `moark/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Modal | `modal/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Model Oracle AI | `model-oracle-ai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Modelis | `modelis/` | -- | :white_check_mark: | -- | -- | -- | -- |
| ModelScope | `modelscope/` | -- | :white_check_mark: | -- | :white_check_mark: | -- | -- |
| Modular | `modular/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Moneo | `moneo/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Moonshot | `moonshot/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Moonshot AI (China) | `moonshotai-cn/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Morph | `morph/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Munito AI | `munito/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Munito AI (EU) | `munito-eu/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Nadir | `nadir/` | -- | :white_check_mark: | -- | -- | -- | -- |
| NaN | `nan/` | -- | :white_check_mark: | -- | -- | -- | -- |
| NanoGPT | `nanogpt/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| NEAR AI Cloud | `nearai/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Nebius AI Studio | `nebius/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Neosantara | `neosantara/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Neuralwatt | `neuralwatt/` | -- | :white_check_mark: | -- | -- | -- | -- |
| NLP Cloud | `nlp_cloud/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Nodecode | `nodecode/` | -- | :white_check_mark: | -- | -- | -- | -- |
| nokeep | `nokeep/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Novita AI | `novita/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Nscale | `nscale/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Nvidia NIM | `nvidia_nim/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Nvidia Riva | `nvidia_riva/` | required | -- | -- | -- | :white_check_mark: | -- |
| Oathbreaker AI | `oathbreaker/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Obscurify.ai | `obscurify/` | -- | :white_check_mark: | -- | -- | -- | -- |
| OCI | `oci/` | required | :white_check_mark: | -- | -- | -- | -- |
| Ofox | `ofox/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Ollama | `ollama/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Ollama Cloud | `ollama-cloud/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Oobabooga | `oobabooga/` | -- | :white_check_mark: | -- | -- | :white_check_mark: | :white_check_mark: |
| OpenAI | `openai/` | -- | :white_check_mark: | :white_check_mark: | :white_check_mark: | :white_check_mark: | :white_check_mark: |
| OpenAI-like | `openai_like/` | required | -- | :white_check_mark: | -- | -- | -- |
| OpenCode Go | `opencode-go/` | -- | :white_check_mark: | -- | -- | -- | -- |
| OpenCode Zen | `opencode/` | -- | :white_check_mark: | -- | -- | -- | -- |
| OpenRouter | `openrouter/` | -- | :white_check_mark: | :white_check_mark: | -- | :white_check_mark: | -- |
| Opper | `opper/` | -- | :white_check_mark: | -- | -- | -- | -- |
| OrcaRouter | `orcarouter/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Outer Labs | `outerlabs/` | -- | :white_check_mark: | -- | -- | -- | -- |
| OVHCloud AI Endpoints | `ovhcloud/` | -- | :white_check_mark: | :white_check_mark: | -- | :white_check_mark: | -- |
| Parallel AI | `parallel_ai/` | -- | -- | -- | -- | -- | -- |
| ParalonCloud | `paraloncloud/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Parasail | `parasail/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Pareto Inference | `pareto/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Pendra | `pendra/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Perplexity AI | `perplexity/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Petals | `petals/` | required | :white_check_mark: | -- | -- | -- | -- |
| PG Vector | `pg_vector/` | required | -- | -- | -- | -- | -- |
| Phala | `phala/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Phase Router | `phase/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Pinstripes | `pinstripes/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Pioneer | `pioneer/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Poe | `poe/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Poolside | `poolside/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Powerspring | `powerspring/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Predibase | `predibase/` | required | :white_check_mark: | -- | -- | -- | -- |
| PrimaLabs | `primalabs/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Prime Inference | `prime/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Prism | `prism/` | -- | :white_check_mark: | -- | -- | -- | -- |
| ProxyStacks Relay | `proxystacks/` | -- | :white_check_mark: | -- | -- | -- | -- |
| PublicAI | `publicai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Pydantic AI Agents | `pydantic_ai_agents/` | required | -- | -- | -- | -- | -- |
| Qianwen AI Platform | `qwen_ai_platform/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Qiniu | `qiniu-ai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| QuickSilver Pro | `quicksilverpro/` | -- | :white_check_mark: | -- | -- | -- | -- |
| RAGFlow | `ragflow/` | required | :white_check_mark: | -- | -- | -- | -- |
| Recraft | `recraft/` | -- | -- | -- | :white_check_mark: | -- | -- |
| Reducto | `reducto/` | required | -- | -- | -- | -- | -- |
| Reflection | `reflection/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Refuseless | `refuseless/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Regolo AI | `regolo-ai/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Reka | `reka/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Replicate | `replicate/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Requesty | `requesty/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Respan | `respan/` | -- | :white_check_mark: | -- | -- | -- | -- |
| routing.run | `routing-run/` | -- | :white_check_mark: | -- | -- | -- | -- |
| RuAPI | `ruapi/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Runcrate | `runcrate/` | -- | :white_check_mark: | -- | -- | -- | -- |
| RunwayML | `runwayml/` | required | -- | -- | -- | -- | -- |
| Sagemaker Chat | `sagemaker_chat/` | required | :white_check_mark: | -- | -- | -- | -- |
| SAGG | `sagg/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Sail | `sail/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Sakana AI | `sakana/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Sambanova | `sambanova/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| SandBase | `sandbase/` | -- | :white_check_mark: | -- | -- | -- | -- |
| SAP Generative AI Hub | `sap/` | required | :white_check_mark: | -- | -- | -- | -- |
| Sarvam | `sarvam/` | -- | :white_check_mark: | -- | -- | -- | -- |
| SayGM | `saygm/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Scaleway | `scaleway/` | -- | :white_check_mark: | -- | -- | -- | -- |
| SCNet Token Plan | `scnet-token-plan/` | -- | :white_check_mark: | -- | -- | -- | -- |
| SCX.ai | `scx-ai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| SearXNG | `searxng/` | required | -- | -- | -- | -- | -- |
| Serper | `serper/` | required | -- | -- | -- | -- | -- |
| SiliconFlow | `siliconflow/` | -- | :white_check_mark: | -- | -- | -- | -- |
| SiliconFlow (China) | `siliconflow-cn/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Snowflake | `snowflake/` | required | :white_check_mark: | -- | -- | -- | -- |
| SOKKAN Router | `sokkan/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Soniox | `soniox/` | required | -- | -- | -- | :white_check_mark: | -- |
| SparrowCodes | `sparrowcodes/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Stability AI | `stability/` | required | -- | -- | -- | -- | -- |
| STACKIT | `stackit/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Standard Compute | `standardcompute/` | -- | :white_check_mark: | -- | -- | -- | -- |
| SteadyRouter | `steadyrouter/` | -- | :white_check_mark: | -- | -- | -- | -- |
| StepFun (China) | `stepfun/` | -- | :white_check_mark: | -- | -- | -- | -- |
| StepFun (Global) | `stepfun-ai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| StepFun Step Plan (China) | `stepfun-step-plan/` | -- | :white_check_mark: | -- | -- | -- | -- |
| StepFun Step Plan (Global) | `stepfun-ai-step-plan/` | -- | :white_check_mark: | -- | -- | -- | -- |
| submodel | `submodel/` | -- | :white_check_mark: | -- | -- | -- | -- |
| SubQ | `subq/` | -- | :white_check_mark: | -- | -- | -- | -- |
| superbot | `superbot-gg/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Synthetic | `synthetic/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Synthorai | `synthorai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Tavily | `tavily/` | required | -- | -- | -- | -- | -- |
| TeamoRouter | `teamorouter/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Tencent | `tencent/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Tencent Coding Plan (China) | `tencent-coding-plan/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Tencent Token Plan | `tencent-token-plan/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Tencent TokenHub | `tencent-tokenhub/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Tensormesh | `tensormesh/` | -- | :white_check_mark: | -- | -- | -- | -- |
| TensorX | `tensorx/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Text Completion Codestral | `text-completion-codestral/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Text Completion OpenAI | `text-completion-openai/` | -- | :white_check_mark: | -- | -- | :white_check_mark: | :white_check_mark: |
| The Grid AI | `the-grid-ai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| TheRouter | `therouter/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Tinfoil | `tinfoil/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| ToAPIs | `toapis/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Together AI | `together_ai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Token Harbor | `tokenharbor/` | -- | :white_check_mark: | -- | -- | -- | -- |
| TokenGo | `tokengo/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Tokenify | `tokenify/` | -- | :white_check_mark: | -- | -- | -- | -- |
| TokenLab | `tokenlab/` | -- | :white_check_mark: | -- | -- | -- | -- |
| TokenWatt | `tokenwatt/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Topaz | `topaz/` | -- | -- | -- | -- | -- | -- |
| Triton | `triton/` | required | :white_check_mark: | -- | -- | -- | -- |
| TrustedRouter | `trustedrouter/` | -- | :white_check_mark: | -- | -- | -- | -- |
| TrustedTokens | `trustedtokens/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Umans AI | `umans-ai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Umans AI Coding Plan | `umans-ai-coding-plan/` | -- | :white_check_mark: | -- | -- | -- | -- |
| UncensuredAI | `uncensuredai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| UnoRouter | `unorouter/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Unrestricted | `unrestricted/` | -- | :white_check_mark: | -- | -- | -- | -- |
| UplinkSwitch | `uplinkswitch/` | required | :white_check_mark: | -- | -- | -- | -- |
| Upstage | `upstage/` | -- | :white_check_mark: | -- | -- | -- | -- |
| V0 | `v0/` | required | :white_check_mark: | -- | -- | -- | -- |
| Vancine | `vancine/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Venice.ai | `venice/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Vercel AI Gateway | `vercel_ai_gateway/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Verda | `verda/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Vertex AI Agent Engine | `vertex_ai/agent_engine/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Vivgrid | `vivgrid/` | -- | :white_check_mark: | -- | -- | -- | -- |
| VLLM | `vllm/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Volcengine | `volcengine/` | -- | :white_check_mark: | :white_check_mark: | -- | -- | -- |
| Volcengine Ark Coding Plan | `volcengine-coding-plan/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Voyage AI | `voyage/` | -- | -- | :white_check_mark: | -- | -- | -- |
| Vultr | `vultr/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Wafer | `wafer.ai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Wallaby | `wallaby/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Wally | `wally/` | -- | :white_check_mark: | -- | -- | -- | -- |
| WandB Inference | `wandb/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Watsonx Text | `watsonx_text/` | required | :white_check_mark: | -- | -- | -- | -- |
| Watt Cloud | `watt/` | -- | :white_check_mark: | -- | -- | -- | -- |
| xAI | `xai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Xiaomi Mimo | `xiaomi_mimo/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Xiaomi Token Plan (China) | `xiaomi-token-plan-cn/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Xiaomi Token Plan (Europe) | `xiaomi-token-plan-ams/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Xiaomi Token Plan (Singapore) | `xiaomi-token-plan-sgp/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Xinference | `xinference/` | -- | -- | :white_check_mark: | -- | -- | -- |
| Xpersona | `xpersona/` | -- | :white_check_mark: | -- | -- | -- | -- |
| xxapi | `xxapi/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Z.AI | `zai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Z.AI Coding Plan | `zai-coding-plan/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Zenifra | `zenifra/` | -- | :white_check_mark: | -- | -- | -- | -- |
| ZenMux | `zenmux/` | -- | :white_check_mark: | -- | -- | -- | -- |
| ZeroGPU | `zerogpu/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Zhipu AI | `zhipuai/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Zhipu AI Coding Plan | `zhipuai-coding-plan/` | -- | :white_check_mark: | -- | -- | -- | -- |
| Zro | `zro/` | -- | :white_check_mark: | -- | -- | -- | -- |

*383 providers total.*

## Usage

Use any provider by prefixing the model name with the provider's routing prefix:

```python
from liter_llm import LiterLLM

client = LiterLLM()

# OpenAI
response = await client.chat("openai/gpt-4o", messages=[
    {"role": "user", "content": "Hello!"}
])

# Anthropic
response = await client.chat("anthropic/claude-3-opus", messages=[
    {"role": "user", "content": "Hello!"}
])

# Groq
response = await client.chat("groq/llama3-70b", messages=[
    {"role": "user", "content": "Hello!"}
])
```

## Custom Providers

Any OpenAI-compatible API can be used as a custom provider by setting the base URL and API key directly:

```python
response = await client.chat("custom/my-model",
    base_url="https://my-api.example.com/v1",
    api_key="my-key",
    messages=[
        {"role": "user", "content": "Hello!"}
    ]
)
```

### A2Agent: verified custom-provider configuration

[A2Agent](https://a2agent.me/) can be configured through the existing runtime custom-provider registry with the OpenAI-compatible API base URL `https://api.a2agent.me/v1` and a user-supplied API key.

A contributor verified the Rust SDK at [commit `013b71d`](https://github.com/xberg-io/liter-llm/pull/498/commits/013b71d82a0550c2b25e0772ab35ca508d9e24d0) on **2026-11-17** using **`deepseek-v4-flash`**: model listing, ordinary and streaming Chat Completions text, a tool call with a tool-result continuation, and authentication-error classification for an invalid key (HTTP 401). Other models and protocols, including Responses and Anthropic Messages, were not tested; this records compatibility testing, not endorsement.

The text and tool requests used `extra_body` set to `{"thinking":{"type":"disabled"}}`.

Register the tested model using existing settings, reading the key from your environment:

```rust
use liter_llm::{
    AuthHeaderFormat, ClientConfigBuilder, CustomProviderConfig, DefaultClient,
    register_custom_provider,
};

register_custom_provider(CustomProviderConfig {
    name: "a2agent".into(),
    base_url: "https://api.a2agent.me/v1".into(),
    auth_header: AuthHeaderFormat::Bearer,
    model_prefixes: vec!["deepseek-v4-flash".into()],
})?;

let config = ClientConfigBuilder::new(std::env::var("A2AGENT_API_KEY")?)
    .load_env(false)
    .build();
let client = DefaultClient::new(config, Some("deepseek-v4-flash"))?;
```

Use `deepseek-v4-flash` as the request model. Registration is process-wide; see [custom providers](/usage/configuration/#custom-providers) for routing and unregistering.

## models.dev providers

Every provider in the [models.dev](https://models.dev) catalog is either served by an entry above, under its models.dev id or the entry's own prefix, or listed below with the reason. A test fails when a catalog sync adds a provider that is neither.

A client created with a provider hint keeps a model whose prefix names a provider added from models.dev, or a models.dev spelling of another one, such as `moonshotai/kimi-k2` on a client hinted at `openrouter`. It also keeps a model that the catalog lists under the hinted provider.

| models.dev id | Why there is no built-in route |
| --- | --- |
| `ai-router` | base URL not confirmed in provider docs |
| `ainetcafe` | The API host and the provider's name or documentation point to different owners. |
| `alibaba-token-plan` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `alibaba-token-plan-cn` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `atomic-chat` | Runs on the local machine. Set base_url to the server's address. |
| `autarcho` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `bailing` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `bothub` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `cedarllm` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `cloudcode` | base URL not confirmed in provider docs |
| `cloudferro-sherlock` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `cloudflare-ai-gateway` | The endpoint URL holds an account identifier. Set base_url to your endpoint. |
| `cloudflare-workers-ai` | The endpoint URL holds an account identifier. Set base_url to your endpoint. |
| `daoxe` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `databricks` | The endpoint URL holds an account identifier. Set base_url to your endpoint. |
| `dinference` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `drun` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `ebcloud` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `freemodel` | Serves the Anthropic Messages format only. Set base_url and hint an anthropic/ model. |
| `frequency` | The API host and the provider's name or documentation point to different owners. |
| `gitlab` | The API is not OpenAI-compatible and liter-llm has no adapter for it. |
| `hostinger-router` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `hpc-ai` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `humain` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `infer` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `infersia` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `infomaniak` | The endpoint URL holds an account identifier. Set base_url to your endpoint. |
| `kimchi` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `klokintegration` | The API host and the provider's name or documentation point to different owners. |
| `kuae-cloud-coding-plan` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `liquid` | The API host and the provider's name or documentation point to different owners. |
| `lynkr` | Runs on the local machine. Set base_url to the server's address. |
| `merge-gateway` | The API is not OpenAI-compatible and liter-llm has no adapter for it. |
| `minimax-cn-coding-plan` | Serves the Anthropic Messages format only. Set base_url and hint an anthropic/ model. |
| `minimax-coding-plan` | Serves the Anthropic Messages format only. Set base_url and hint an anthropic/ model. |
| `mixlayer` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `neon` | The endpoint URL holds an account identifier. Set base_url to your endpoint. |
| `neosmith` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `oci` | OCI Generative AI needs a regional endpoint. Set base_url to it. |
| `openreason` | base URL not confirmed in provider docs |
| `perplexity-agent` | Serves the Responses API only, at a path liter-llm does not route chat to. |
| `privatemode-ai` | Runs on the local machine. Set base_url to the server's address. |
| `qihang-ai` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `qvac` | The API is not OpenAI-compatible and liter-llm has no adapter for it. |
| `rayline` | Serves the Anthropic Messages format only. Set base_url and hint an anthropic/ model. |
| `runinfra` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `salad-cloud` | The API is not OpenAI-compatible and liter-llm has no adapter for it. |
| `sap-ai-core` | The API is not OpenAI-compatible and liter-llm has no adapter for it. |
| `sensenova` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `snowflake-cortex` | The endpoint URL holds an account identifier. Set base_url to your endpoint. |
| `stepping-stone` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `subconscious` | Serves the Anthropic Messages format only. Set base_url and hint an anthropic/ model. |
| `teapot-router` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `tencent-token-plan-intl` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `tenstorrent` | base URL not confirmed in provider docs |
| `thinkingmachines` | Serves the Anthropic Messages format only. Set base_url and hint an anthropic/ model. |
| `tokenrouter` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `unbiased` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `uplinkswitch` | Its API domain was registered in October 2026. Set base_url to its endpoint to send it a key. |
| `vispark` | The provider's documentation did not confirm the base URL that models.dev lists. |
| `watsonx` | The API is not OpenAI-compatible and liter-llm has no adapter for it. |
| `zeldoc` | The provider's documentation did not confirm the base URL that models.dev lists. |

## Provider Registry

The full provider registry with base URLs, auth configuration, and model mappings is available at [schemas/providers.json](https://github.com/xberg-io/liter-llm/blob/main/schemas/providers.json).
