// Runs part of a model's layers with stock llama.cpp, for inference spread over several machines.
//
//   layer-engine [--head head.gguf] [--layers part.gguf --seqs N --ctx TOKENS_PER_SEQ
//                 --threads N --gpu-layers N --cache-type f16|q8_0]
//
// The parts are cut by `hivemind_petals::shard`. The process talks to the Worker that started it over stdin and
// stdout only: it opens no socket and reads no file but its parts. Integers and floats are little-endian.
//
//   request:  u32 length, u32 id, u8 op, payload         (length counts what follows it)
//   response: u32 length, u32 id, u8 status, payload     (status 0: ok, 1: the payload is an error message)
//
// Responses keep the order of requests. Forward requests that wait together run in one batch.

#include "chat.h"
#include "ggml-backend.h"
#include "ggml.h"
#include "gguf.h"
#include "llama.h"

#include <nlohmann/json.hpp>

#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <deque>
#include <fstream>
#include <map>
#include <memory>
#include <mutex>
#include <set>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#endif

static_assert(sizeof(float) == 4 && sizeof(llama_token) == 4, "unexpected type sizes");

namespace {

constexpr uint32_t MAX_FRAME = 256u << 20;

enum Op : uint8_t { INFO = 1, RENDER = 2, TOKENIZE = 3, EMBED = 4, PIECE = 5, OPEN = 6, FORWARD = 7, CLOSE = 8 };

struct Request {
    uint32_t id = 0;
    uint8_t op = 0;
    std::vector<uint8_t> payload;
};

struct Reader {
    const std::vector<uint8_t> & bytes;
    size_t at = 0;

    template <typename T> T get() {
        if (bytes.size() - at < sizeof(T)) {
            throw std::runtime_error("the request is too short");
        }
        T value;
        std::memcpy(&value, bytes.data() + at, sizeof(T));
        at += sizeof(T);
        return value;
    }

    template <typename T> std::vector<T> rest() {
        const size_t left = bytes.size() - at;
        if (left == 0 || left % sizeof(T) != 0) {
            throw std::runtime_error("the request has a bad length");
        }
        std::vector<T> values(left / sizeof(T));
        std::memcpy(values.data(), bytes.data() + at, left);
        at = bytes.size();
        return values;
    }
};

bool read_exact(void * into, size_t count) { return std::fread(into, 1, count, stdin) == count; }

void respond(uint32_t id, uint8_t status, const void * payload, size_t size) {
    const uint32_t length = uint32_t(size) + 5;
    std::fwrite(&length, 4, 1, stdout);
    std::fwrite(&id, 4, 1, stdout);
    std::fwrite(&status, 1, 1, stdout);
    if (size > 0) {
        std::fwrite(payload, 1, size, stdout);
    }
    std::fflush(stdout);
}

void respond_error(uint32_t id, const std::string & message) { respond(id, 1, message.data(), message.size()); }

// llama.cpp releases differ in how they return a rendered prompt.
inline std::string text_of(const std::string & prompt) { return prompt; }
template <typename Prompt> auto text_of(const Prompt & prompt) -> decltype(prompt.str()) { return prompt.str(); }

// Tokenizer, chat template and token embeddings.
class Head {
  public:
    explicit Head(const std::string & path) {
        llama_model_params params = llama_model_default_params();
        params.vocab_only = true;
        params.n_gpu_layers = 0;
        model.reset(llama_model_load_from_file(path.c_str(), params));
        if (!model) {
            throw std::runtime_error("the head part could not be loaded");
        }
        vocab = llama_model_get_vocab(model.get());
        templates = common_chat_templates_init(model.get(), "");

        ggml_context * raw = nullptr;
        std::unique_ptr<gguf_context, decltype(&gguf_free)> meta(
            gguf_init_from_file(path.c_str(), { /*no_alloc*/ true, /*ctx*/ &raw }), gguf_free);
        std::unique_ptr<ggml_context, decltype(&ggml_free)> shapes(raw, ggml_free);
        const int64_t id = meta ? gguf_find_tensor(meta.get(), "token_embd.weight") : -1;
        const ggml_tensor * table = raw ? ggml_get_tensor(raw, "token_embd.weight") : nullptr;
        if (id < 0 || table == nullptr) {
            throw std::runtime_error("the head part has no token embeddings");
        }
        hidden = table->ne[0];
        words = table->ne[1];
        type = table->type;
        row = ggml_row_size(type, hidden);
        offset = gguf_get_data_offset(meta.get()) + gguf_get_tensor_offset(meta.get(), id);
        file.open(path, std::ios::binary);
        if (type != GGML_TYPE_F32 && ggml_get_type_traits(type)->to_float == nullptr) {
            throw std::runtime_error("the token embeddings have an unsupported type");
        }
        ggml_quantize_init(type);
    }

    std::string render(const std::string & body) const {
        common_chat_templates_inputs inputs;
        for (const auto & turn : nlohmann::json::parse(body)) {
            common_chat_msg message;
            message.role = turn.at("role").get<std::string>();
            message.content = turn.at("content").get<std::string>();
            inputs.messages.push_back(message);
        }
        return text_of(common_chat_templates_apply(templates.get(), inputs).prompt);
    }

    std::vector<llama_token> tokenize(const std::string & text) const {
        const int32_t need = -llama_tokenize(vocab, text.data(), int32_t(text.size()), nullptr, 0, true, true);
        std::vector<llama_token> tokens(need > 0 ? need : 0);
        if (need > 0 && llama_tokenize(vocab, text.data(), int32_t(text.size()), tokens.data(), need, true, true) != need) {
            throw std::runtime_error("the prompt could not be tokenized");
        }
        return tokens;
    }

    std::vector<float> embed(const std::vector<llama_token> & tokens) {
        std::vector<float> out(tokens.size() * hidden);
        std::vector<char> stored(row);
        for (size_t i = 0; i < tokens.size(); i++) {
            if (tokens[i] < 0 || tokens[i] >= words) {
                throw std::runtime_error("the token is not in the vocabulary");
            }
            file.seekg(std::streamoff(offset + row * size_t(tokens[i])));
            if (!file.read(stored.data(), std::streamsize(row))) {
                throw std::runtime_error("the token embeddings could not be read");
            }
            float * into = out.data() + i * hidden;
            if (type == GGML_TYPE_F32) {
                std::memcpy(into, stored.data(), row);
            } else {
                ggml_get_type_traits(type)->to_float(stored.data(), into, hidden);
            }
        }
        return out;
    }

    // Whether the token ends the answer, then its text.
    std::string piece(llama_token token) const {
        if (token < 0 || token >= words) {
            throw std::runtime_error("the token is not in the vocabulary");
        }
        std::string text(256, '\0');
        int32_t length = llama_token_to_piece(vocab, token, text.data(), int32_t(text.size()), 0, false);
        if (length < 0) {
            text.resize(size_t(-length));
            length = llama_token_to_piece(vocab, token, text.data(), int32_t(text.size()), 0, false);
        }
        text.resize(size_t(length > 0 ? length : 0));
        return std::string(1, llama_vocab_is_eog(vocab, token) ? '\1' : '\0') + text;
    }

    int64_t hidden = 0;

  private:
    struct FreeModel {
        void operator()(llama_model * model) const { llama_model_free(model); }
    };
    std::unique_ptr<llama_model, FreeModel> model;
    const llama_vocab * vocab = nullptr;
    common_chat_templates_ptr templates;
    std::ifstream file;
    ggml_type type = GGML_TYPE_F32;
    int64_t words = 0;
    size_t row = 0;
    size_t offset = 0;
};

struct Settings {
    std::string head;
    std::string layers;
    uint32_t seqs = 1;
    uint32_t ctx = 4096;
    int32_t threads = 4;
    int32_t gpu_layers = 0;
    ggml_type cache = GGML_TYPE_Q8_0;
};

struct Forward {
    uint32_t id;
    uint32_t seq;
    uint32_t pos;
    bool sample;
    std::vector<float> hidden;
    size_t tokens = 0;
};

// llama_decode takes embeddings in every pinned release; newer ones only prefer another name for it.
#if defined(__GNUC__)
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wdeprecated-declarations"
#elif defined(_MSC_VER)
#pragma warning(suppress : 4996)
#endif
int32_t decode(llama_context * context, const llama_batch & batch) { return llama_decode(context, batch); }
#if defined(__GNUC__)
#pragma GCC diagnostic pop
#endif

class Layers {
  public:
    explicit Layers(const Settings & settings) : seqs(settings.seqs), ctx_per_seq(settings.ctx) {
        llama_model_params model_params = llama_model_default_params();
        model_params.n_gpu_layers = settings.gpu_layers;
        model.reset(llama_model_load_from_file(settings.layers.c_str(), model_params));
        if (!model) {
            throw std::runtime_error("the layers could not be loaded");
        }
        hidden = llama_model_n_embd(model.get());
        tail = llama_vocab_n_tokens(llama_model_get_vocab(model.get())) > 1;
        last_layer = "l_out-" + std::to_string(llama_model_n_layer(model.get()) - 1);

        llama_context_params params = llama_context_default_params();
        params.n_ctx = settings.ctx * settings.seqs;
        params.n_seq_max = settings.seqs;
        params.n_batch = BATCH;
        params.n_ubatch = BATCH;
        params.n_threads = settings.threads;
        params.n_threads_batch = settings.threads;
        params.type_k = settings.cache;
        params.type_v = settings.cache;
        params.flash_attn_type = LLAMA_FLASH_ATTN_TYPE_ENABLED;
        // One stream keeps the rows of a batch in the order they were given.
        params.kv_unified = true;
        if (!tail) {
            params.cb_eval = &Layers::observe;
            params.cb_eval_user_data = this;
        }
        context.reset(llama_init_from_model(model.get(), params));
        if (!context) {
            throw std::runtime_error("the context could not be created");
        }
    }

    void open(uint32_t seq, float temperature, float top_p, uint32_t seed) {
        check(seq);
        close(seq);
        std::shared_ptr<llama_sampler> chain(
            llama_sampler_chain_init(llama_sampler_chain_default_params()), llama_sampler_free);
        if (temperature <= 0.0f) {
            llama_sampler_chain_add(chain.get(), llama_sampler_init_greedy());
        } else {
            // The order and values llama-server uses when a request names only these two.
            llama_sampler_chain_add(chain.get(), llama_sampler_init_top_k(40));
            llama_sampler_chain_add(chain.get(), llama_sampler_init_top_p(top_p, 1));
            llama_sampler_chain_add(chain.get(), llama_sampler_init_min_p(0.05f, 1));
            llama_sampler_chain_add(chain.get(), llama_sampler_init_temp(temperature));
            llama_sampler_chain_add(chain.get(), llama_sampler_init_dist(seed));
        }
        samplers[seq] = chain;
        next[seq] = 0;
    }

    void close(uint32_t seq) {
        check(seq);
        llama_memory_seq_rm(llama_get_memory(context.get()), llama_seq_id(seq), -1, -1);
        samplers.erase(seq);
        next.erase(seq);
    }

    void validate(Forward & work) const {
        check(work.seq);
        const auto expected = next.find(work.seq);
        if (expected == next.end()) {
            throw std::runtime_error("the sequence is not open");
        }
        if (work.hidden.size() % size_t(hidden) != 0) {
            throw std::runtime_error("the hidden states have a bad width");
        }
        work.tokens = work.hidden.size() / size_t(hidden);
        if (work.pos != expected->second) {
            throw std::runtime_error("the position does not follow the last one");
        }
        if (work.tokens > BATCH || work.pos + work.tokens > ctx_per_seq) {
            throw std::runtime_error("the sequence is longer than the context");
        }
    }

    // Runs requests of different sequences, at most BATCH tokens together, and answers each.
    void forward(std::vector<Forward> & work) {
        size_t total = 0;
        for (const auto & item : work) {
            total += item.tokens;
        }
        std::vector<float> embd;
        embd.reserve(total * size_t(hidden));
        std::vector<llama_pos> pos;
        std::vector<int32_t> seq_count(total, 1);
        std::vector<llama_seq_id> seq_ids;
        std::vector<int8_t> logits;
        for (const auto & item : work) {
            embd.insert(embd.end(), item.hidden.begin(), item.hidden.end());
            for (size_t i = 0; i < item.tokens; i++) {
                pos.push_back(llama_pos(item.pos + i));
                seq_ids.push_back(llama_seq_id(item.seq));
                // A middle part needs the state of every token, so all of them count as outputs.
                logits.push_back(!tail || (item.sample && i + 1 == item.tokens) ? 1 : 0);
            }
        }
        std::vector<llama_seq_id *> seq_ptrs;
        for (auto & id : seq_ids) {
            seq_ptrs.push_back(&id);
        }
        llama_batch batch = {};
        batch.n_tokens = int32_t(total);
        batch.embd = embd.data();
        batch.pos = pos.data();
        batch.n_seq_id = seq_count.data();
        batch.seq_id = seq_ptrs.data();
        batch.logits = logits.data();
        observed.clear();
        const int32_t status = decode(context.get(), batch);
        if (status != 0 || (!tail && observed.size() != total * size_t(hidden))) {
            for (const auto & item : work) {
                // The cache may hold part of the batch, so these sequences cannot go on.
                close(item.seq);
                respond_error(item.id, "the layers could not be computed");
            }
            return;
        }
        size_t row = 0;
        for (const auto & item : work) {
            next[item.seq] = item.pos + uint32_t(item.tokens);
            if (!tail) {
                respond(item.id, 0, observed.data() + row * size_t(hidden), item.hidden.size() * sizeof(float));
            } else if (item.sample) {
                const llama_token token =
                    llama_sampler_sample(samplers[item.seq].get(), context.get(), int32_t(row + item.tokens - 1));
                respond(item.id, 0, &token, sizeof(token));
            } else {
                respond(item.id, 0, nullptr, 0);
            }
            row += item.tokens;
        }
    }

    static constexpr uint32_t BATCH = 512;
    int64_t hidden = 0;
    bool tail = false;
    uint32_t seqs;
    uint32_t ctx_per_seq;

  private:
    void check(uint32_t seq) const {
        if (seq >= seqs) {
            throw std::runtime_error("there is no such sequence");
        }
    }

    // Copies the output of the last layer, which comes before the placeholder norm and output matrix.
    static bool observe(ggml_tensor * tensor, bool ask, void * data) {
        auto * self = static_cast<Layers *>(data);
        const bool wanted = self->last_layer == tensor->name;
        if (!ask && wanted) {
            const size_t count = size_t(ggml_nelements(tensor));
            const size_t from = self->observed.size();
            if (tensor->type != GGML_TYPE_F32 || !ggml_is_contiguous(tensor)) {
                return false;
            }
            self->observed.resize(from + count);
            ggml_backend_tensor_get(tensor, self->observed.data() + from, 0, count * sizeof(float));
        }
        return ask ? wanted : true;
    }

    struct FreeModel {
        void operator()(llama_model * model) const { llama_model_free(model); }
    };
    struct FreeContext {
        void operator()(llama_context * context) const { llama_free(context); }
    };
    std::unique_ptr<llama_model, FreeModel> model;
    std::unique_ptr<llama_context, FreeContext> context;
    std::map<uint32_t, std::shared_ptr<llama_sampler>> samplers;
    std::map<uint32_t, uint32_t> next;
    std::string last_layer;
    std::vector<float> observed;
};

class Queue {
  public:
    void push(Request request) {
        std::lock_guard<std::mutex> guard(lock);
        waiting.push_back(std::move(request));
        ready.notify_one();
    }

    void finish() {
        std::lock_guard<std::mutex> guard(lock);
        done = true;
        ready.notify_one();
    }

    // Everything that is waiting, or nothing once stdin has closed.
    std::deque<Request> take() {
        std::unique_lock<std::mutex> guard(lock);
        ready.wait(guard, [&] { return done || !waiting.empty(); });
        return std::exchange(waiting, {});
    }

  private:
    std::mutex lock;
    std::condition_variable ready;
    std::deque<Request> waiting;
    bool done = false;
};

void read_requests(Queue & queue) {
    for (;;) {
        uint32_t length = 0;
        Request request;
        if (!read_exact(&length, 4) || length < 5 || length > MAX_FRAME || !read_exact(&request.id, 4) ||
            !read_exact(&request.op, 1)) {
            break;
        }
        request.payload.resize(length - 5);
        if (!request.payload.empty() && !read_exact(request.payload.data(), request.payload.size())) {
            break;
        }
        queue.push(std::move(request));
    }
    queue.finish();
}

void answer(const Request & request, Head * head, Layers * layers) {
    Reader reader{ request.payload };
    const auto need_head = [&]() -> Head & {
        if (head == nullptr) {
            throw std::runtime_error("this engine has no head part");
        }
        return *head;
    };
    const auto need_layers = [&]() -> Layers & {
        if (layers == nullptr) {
            throw std::runtime_error("this engine has no layers");
        }
        return *layers;
    };
    switch (request.op) {
        case INFO: {
            nlohmann::json info = {
                { "hidden", layers ? layers->hidden : head->hidden },
                { "head", head != nullptr },
                { "layers", layers != nullptr },
                { "tail", layers != nullptr && layers->tail },
                { "seqs", layers ? layers->seqs : 0 },
                { "ctx", layers ? layers->ctx_per_seq : 0 },
                { "batch", Layers::BATCH },
            };
            const std::string text = info.dump();
            return respond(request.id, 0, text.data(), text.size());
        }
        case RENDER: {
            const std::string text = need_head().render(std::string(request.payload.begin(), request.payload.end()));
            return respond(request.id, 0, text.data(), text.size());
        }
        case TOKENIZE: {
            const auto tokens = need_head().tokenize(std::string(request.payload.begin(), request.payload.end()));
            return respond(request.id, 0, tokens.data(), tokens.size() * sizeof(llama_token));
        }
        case EMBED: {
            const auto rows = need_head().embed(reader.rest<llama_token>());
            return respond(request.id, 0, rows.data(), rows.size() * sizeof(float));
        }
        case PIECE: {
            const std::string text = need_head().piece(reader.get<llama_token>());
            return respond(request.id, 0, text.data(), text.size());
        }
        case OPEN: {
            const auto seq = reader.get<uint32_t>();
            const auto temperature = reader.get<float>();
            const auto top_p = reader.get<float>();
            need_layers().open(seq, temperature, top_p, reader.get<uint32_t>());
            return respond(request.id, 0, nullptr, 0);
        }
        case CLOSE: {
            need_layers().close(reader.get<uint32_t>());
            return respond(request.id, 0, nullptr, 0);
        }
        default: throw std::runtime_error("unknown request");
    }
}

void serve(Queue & queue, Head * head, Layers * layers) {
    for (;;) {
        std::deque<Request> requests = queue.take();
        if (requests.empty()) {
            return;
        }
        std::vector<Forward> batch;
        std::set<uint32_t> in_batch;
        size_t tokens = 0;
        const auto flush = [&] {
            if (!batch.empty()) {
                layers->forward(batch);
            }
            batch.clear();
            in_batch.clear();
            tokens = 0;
        };
        for (auto & request : requests) {
            try {
                if (request.op != FORWARD) {
                    flush();
                    answer(request, head, layers);
                    continue;
                }
                if (layers == nullptr) {
                    throw std::runtime_error("this engine has no layers");
                }
                Reader reader{ request.payload };
                Forward work;
                work.id = request.id;
                work.seq = reader.get<uint32_t>();
                work.pos = reader.get<uint32_t>();
                work.sample = reader.get<uint8_t>() != 0;
                work.hidden = reader.rest<float>();
                if (in_batch.count(work.seq) != 0) {
                    flush();
                }
                layers->validate(work);
                if (tokens + work.tokens > Layers::BATCH) {
                    flush();
                }
                tokens += work.tokens;
                in_batch.insert(work.seq);
                batch.push_back(std::move(work));
            } catch (const std::exception & error) {
                flush();
                respond_error(request.id, error.what());
            }
        }
        flush();
    }
}

Settings parse(int argc, char ** argv) {
    Settings settings;
    for (int i = 1; i + 1 < argc; i += 2) {
        const std::string name = argv[i];
        const std::string value = argv[i + 1];
        if (name == "--head") {
            settings.head = value;
        } else if (name == "--layers") {
            settings.layers = value;
        } else if (name == "--seqs") {
            settings.seqs = uint32_t(std::stoul(value));
        } else if (name == "--ctx") {
            settings.ctx = uint32_t(std::stoul(value));
        } else if (name == "--threads") {
            settings.threads = std::stoi(value);
        } else if (name == "--gpu-layers") {
            settings.gpu_layers = std::stoi(value);
        } else if (name == "--cache-type" && (value == "f16" || value == "q8_0")) {
            settings.cache = value == "f16" ? GGML_TYPE_F16 : GGML_TYPE_Q8_0;
        } else {
            throw std::runtime_error("unknown option " + name + " " + value);
        }
    }
    if ((settings.head.empty() && settings.layers.empty()) || argc % 2 == 0 || settings.seqs == 0 ||
        settings.seqs > 64 || settings.ctx == 0 || settings.ctx > (1u << 20) / settings.seqs * 4 ||
        settings.threads < 1 || settings.threads > 1024) {
        throw std::runtime_error("bad options");
    }
    return settings;
}

} // namespace

int main(int argc, char ** argv) {
#ifdef _WIN32
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
#endif
    llama_log_set([](ggml_log_level level, const char * text, void *) {
        if (level >= GGML_LOG_LEVEL_WARN && level != GGML_LOG_LEVEL_CONT) {
            std::fputs(text, stderr);
        }
    }, nullptr);
    try {
        const Settings settings = parse(argc, argv);
        ggml_backend_load_all();
        llama_backend_init();
        std::unique_ptr<Head> head;
        std::unique_ptr<Layers> layers;
        if (!settings.head.empty()) {
            head = std::make_unique<Head>(settings.head);
        }
        if (!settings.layers.empty()) {
            layers = std::make_unique<Layers>(settings);
        }
        if (head && layers && head->hidden != layers->hidden) {
            throw std::runtime_error("the parts belong to different models");
        }
        Queue queue;
        std::thread reader([&] { read_requests(queue); });
        serve(queue, head.get(), layers.get());
        reader.join();
    } catch (const std::exception & error) {
        std::fprintf(stderr, "layer-engine: %s\n", error.what());
        return 1;
    }
    return 0;
}
